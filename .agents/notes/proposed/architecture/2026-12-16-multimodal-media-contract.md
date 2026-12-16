# Agent Note: Multimodal media contract

Status: proposed

## Problem

Loom's multimodal surface is a partial image-only path. `ContentBlock::Image`
carries inline base64 only, provider adapters silently drop images nested inside
`ToolResult` blocks, token estimation and output budgets count images as zero
characters, and the user input pipeline (`Agent::run`, steering, hooks) is
string-only. There is no contract for audio, video or generic files, no storage
for large media outside the JSONL transcript, and no capability gate: a request
carrying an unsupported media type either fails opaquely or is silently
degraded. This sits in the v2 baseline described in
[Loom harness v2 architecture](../../implemented/architecture/2026-12-16-loom-harness-v2.md);
the wire format consumed by the new app-server is defined in
[App-server protocol](2026-12-16-app-server-protocol.md) and the structured
errors it relies on in
[Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md).

## Proposal

### Unified media content block

Replace `ContentBlock::Image { media_type, data }` with a single media block:

```rust
ContentBlock::Media {
    kind: MediaKind,             // Image | Audio | Video | File
    media_type: String,          // MIME type, e.g. "image/png"
    source: MediaSource,
    name: Option<String>,
}

enum MediaSource {
    Base64 { data: String },
    Url { url: String },
    Artifact(ArtifactRef),
}
```

- Serialized with serde tag `"media"`.
- Custom deserialization accepts the legacy `{"type":"image","media_type","data"}`
  shape and normalizes it to `Media { kind: Image, source: Base64 { .. } }`.
- The old `Image` variant is removed across the workspace; session schema v2
  needs no version bump because reads accept both shapes and writes emit the new
  one.
- `ToolResult` content continues to allow nested `ContentBlock`s, including
  media.

### Blob storage

Add a generic blob contract to core:

```rust
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError>;
    async fn read(&self, r: &ArtifactRef, offset: usize, limit: usize) -> Result<Vec<u8>, LoomError>;
}
```

- `ArtifactRef { id, location, bytes, sha256: Option<String> }` (extend the
  existing type with optional `sha256`).
- The reference `FileBlobStore` lives under workspace `.loom/blobs/`, addressed
  by content hash (sha256), which gives natural deduplication.
- Session deletion does not garbage-collect blobs; GC is deferred to avoid
  cross-session reference counting.
- `apply_output_budget` migrates onto `BlobStore`: the serialized `Artifact`
  JSON is stored as a blob and the truncation note references its `ArtifactRef`.

### Attachments

- `AttachmentRef { ref, name, media_type, bytes, sha256, kind }`.
- Upload transaction methods over the protocol:
  `attachment/begin { upload_id, session_id, name, mime, total_bytes, total_chunks, sha256 }`
  → `attachment/chunk { upload_id, chunk_index, data }` → `attachment/commit` /
  `attachment/abort`. `begin` is idempotent and resumable (returns
  `next_chunk_index` or an already-committed ref).
- Limits: 20 MiB per file, 512 KiB decoded per chunk, at most 64 chunks,
  sha256 verification on commit.
- `artifact/read { ref, offset, limit }` performs chunked reads shared by
  attachment preview and truncated tool output.

### Resolution and provider boundary

- Providers accept only `MediaSource::Base64` and `MediaSource::Url`. URLs are
  passed through verbatim, never fetched by loom.
- `MediaSource::Artifact` is resolved at request-build time by an app-layer
  resolver middleware using `BlobStore`, materializing it into
  `MediaSource::Base64` (with size/type validation). Provider crates therefore
  never depend on `BlobStore`.
- Protocol `session/prompt` accepts only uploaded attachment refs, never
  arbitrary URLs; only embedded or programmatic callers may construct `Url`
  sources directly.

### Provider media matrix (this phase)

- Anthropic: images from Base64 and URL sources; `File` with
  `application/pdf` → base64 `document` block; nested `ToolResult` media is
  mapped (fixing the silent drop); media inside an error tool result is split
  into a following user message (mirroring pi).
- OpenAI (Chat Completions): images from data-URI and URL sources; media in
  tool results is merged into a following user message (with the text-only
  placeholder `(see attached image)` when the tool result has no text); PDF
  files are unsupported.
- Audio and video encoding is unsupported in both adapters this phase and
  returns structured `unsupported_media`.
- Add `Modality::Video` to the provider catalog and use `supports_input` as a
  hard capability gate. Unsupported media produces the non-retryable
  `unsupported_media` error; nothing is silently dropped or replaced with a
  placeholder.

### Accounting and budgets

- Default token estimates per media block: Image = 1200, Audio = 2000,
  Video = 4000, File = 1000 (configurable). These replace the current zero
  contribution in compaction estimation, output budget and usage estimation.
- Context media count limit defaults to 5 image-kind media via
  `[media] max_context_images`. When exceeded, the oldest media is replaced in
  the model-visible projection with the text placeholder
  `"[image omitted: <media_type> <bytes> bytes; ref <id>]"`; the raw session
  entries are never modified.
- No automatic resize/recompression this phase: only byte-limit validation and
  a structured error when exceeded.
- `Read` returns a `Media` block for png/jpeg/gif/webp files up to a
  configurable default of 5 MiB.

### Input pipeline

- New `AgentInput { content: Vec<ContentBlock> }` accepted by `Agent::run`,
  the steering queue, and `Hook::transform_input`; `From<&str>` / `From<String>`
  convenience conversions preserve ergonomic text callers.
- `CodingSession::run_turn` and the REPL pipeline accept content blocks; the
  REPL adds `@path` attachment syntax.

## Alternatives considered

**Inline base64 everywhere (wire and session).** Matches pi and agentscope, but
multi-megabyte base64 strings corrupt the cost of NDJSON frames, JSONL
transcripts, replay and read-modify-write of session files. Attachments plus a
content-addressed blob store keep the wire and transcript small and make
`artifact/read` reusable for truncated tool output.

**Attachment references without a blob store.** A ref is useless unless some
component owns the bytes and can serve ranged reads. A workspace-scoped
content-addressed blob store also solves deduplication and tool-output spill
with one mechanism.

**Silent placeholder downgrade on unsupported models.** pi downgrades images to
text placeholders when the model has no vision input. Silently changing what
the model sees hides misconfiguration as a model-quality problem; a structured
`unsupported_media` error makes the capability mismatch observable and lets
callers opt into any future downgrade policy explicitly.

**Automatic downscaling in this phase.** Resizing requires image codec
dependencies and model-specific size profiles. Validation plus structured errors
covers the immediate correctness gap; resizing can be added behind the same
resolution middleware without changing the content contract.

**Separate media variants per kind with duplicated fields.** `Image { .. }`,
`Audio { .. }`, `Video { .. }`, `File { .. }` variants repeat the source and
metadata fields and force every match to enumerate kinds. One `Media` block with
`MediaKind` keeps provider conversion and accounting uniform.

**Protocol accepting arbitrary URLs.** Letting clients pass remote URLs turns
the backend into an SSRF surface and makes session replay non-deterministic
(remote content can change or disappear). Uploaded refs make the session
self-contained.

## Acceptance criteria

- `ContentBlock::Media` is the only media content block; legacy `image` JSON
  deserializes into it and round-trips as `media`.
- Nested media in `ToolResult` reaches Anthropic and OpenAI requests in the
  provider-appropriate shape, with the Anthropic error-tool-result split and
  OpenAI follow-up user message behaviors covered by wiremock tests.
- Requests with a media kind unsupported by the target model fail with the
  structured `unsupported_media` error rather than a dropped block.
- `BlobStore` + `FileBlobStore` store attachments and spilled tool outputs;
  `artifact/read` returns arbitrary slices of either.
- Attachment upload enforces the stated size/chunk/checksum limits and resumes
  idempotently.
- Token estimation counts media per the default constants; media beyond the
  configured context limit is replaced by the documented placeholder in the
  model-visible projection while session entries remain intact.
- `Agent::run`, steering and `Hook::transform_input` accept `AgentInput`;
  text-only callers continue to work via `From<&str>`/`From<String>`.
- `Read` returns media blocks for supported image types within the configured
  size limit.

## Risks

- Removing `ContentBlock::Image` and the old `LoomError` shape is a breaking
  workspace-wide change; all crates and tests migrate in the same change.
- Providers still need to encode provider quirks (Anthropic error-tool-result
  image split, OpenAI tool-result media hoisting); future providers must plug
  into the same matrix or fail with `unsupported_media`.
- Content-addressed blobs without GC grow the workspace store until a future
  cleanup pass; acceptable while sessions are user-local.
- URL passthrough assumes the provider can fetch the URL; a provider that
  rejects URLs surfaces its own error, and the model cannot inspect URL content
  offline.
- Fixed per-block token estimates are approximations and will drift from real
  multimodal tokenizer costs; they are configurable as a mitigation.
- The 1000-line Rust file-size ratchet constrains where new media/accounting
  code can live; modules must be split rather than extended past the limit.
