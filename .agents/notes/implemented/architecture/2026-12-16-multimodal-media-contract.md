# Agent Note: Multimodal media contract

Status: implemented

## Problem

Loom's multimodal surface was a partial image-only path. `ContentBlock::Image`
carried inline base64 only, provider adapters silently dropped images nested
inside `ToolResult` blocks, token estimation and output budgets counted images
as zero characters, and the user input pipeline (`Agent::run`, steering, hooks)
was string-only. There was no contract for audio, video or generic files, no
storage for large media outside the JSONL transcript, and no capability gate: a
request carrying an unsupported media type either failed opaquely or was
silently degraded. This sits in the v2 baseline described in
[Loom harness v2 architecture](2026-12-16-loom-harness-v2.md); the wire format
consumed by the app-server is defined in
[App-server protocol](2026-12-16-app-server-protocol.md) and the structured
errors it relies on in
[Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes the crate placement here: `ArtifactRef` stays in core, while
`Artifact`, `BlobStore`, output-budget code, and `FileBlobStore` live in
`loom-artifacts`; media token estimates live in `loom-compaction`.

## Decision

### Unified media content block

`ContentBlock::Image { media_type, data }` is replaced by a single media block:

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
- Custom `ContentBlock` deserialization accepts the legacy
  `{"type":"image","media_type","data"}` shape, including inside nested
  `ToolResult` content, and normalizes it to `Media { kind: Image, source: Base64 { .. } }`.
- The old `Image` variant is removed across the workspace; session schema v2
  needs no version bump because reads accept both shapes and writes emit the new
  one (covered by session media and entry-serde tests).
- `ToolResult` keeps nested `ContentBlock` content, including media, and gains
  `error: Option<LoomError>` (skipped when `None`) so structured tool failures
  survive persistence and wire projection.
- `AgentInput { content: Vec<ContentBlock> }` is the user-turn input type with
  `From<&str>`, `From<String>`, `From<Vec<ContentBlock>>`, and `From<Message>`.
  `Agent::run`, `Agent::steer`, the steering queue, `Hook::transform_input(&mut AgentInput)`,
  and `CodingSession::run_turn` all accept it; the Lua hook layer exposes a
  single text block as `ev.input` and multi/media input as `ev.content`.

### Blob storage

`loom-artifacts` defines the generic blob contract (`BlobStore`) and
`Artifact`; `ArtifactRef` stays in `loom-core` (`artifact.rs`):

```rust
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError>;
    async fn read(&self, r: &ArtifactRef, offset: usize, limit: usize) -> Result<Vec<u8>, LoomError>;
}
```

- `ArtifactRef { id, location, bytes, sha256: Option<String> }`.
- `loom_artifacts::file::FileBlobStore` lives in `loom-artifacts` and is used by
  the coding agent (`.loom/blobs/<sha256>` under the workspace), addressed by
  content hash, written atomically through a temp file and rename, and
  deduplicated because identical bytes map to the same path.
- Session deletion does not garbage-collect blobs; GC is deferred to avoid
  cross-session reference counting.
- `loom_artifacts::apply_output_budget` takes `Option<&dyn BlobStore>`: the
  serialized `Artifact` JSON is stored as a blob and the truncation note
  references its `ArtifactRef`; media blocks stay in the result (they do not
  count toward the text budget) and `error` is preserved. The coding agent
  wires it through `OutputBudgetMiddleware`.

### Attachments

- `AttachmentRef { ref, name, media_type, bytes, sha256, kind }`; every `ref`
  field on the wire holds the full core `ArtifactRef` object, and
  `PromptContent::Attachment` flattens `AttachmentRef` alongside its `type` tag.
- Upload transaction methods over the protocol:
  `attachment/begin { upload_id, session_id, name, mime, total_bytes, total_chunks, sha256 }`
  → `attachment/chunk { upload_id, chunk_index, data_base64 }` → `attachment/commit` /
  `attachment/abort`. `begin` is idempotent and resumable (returns
  `next_chunk_index` or an already-committed ref).
- Limits: 20 MiB per file, 512 KiB decoded per chunk, at most 64 chunks,
  sha256 verification on commit (digest via `ring`). Commit stores the bytes
  through the blob store, so duplicate uploads collapse to one blob.
- `artifact/read { ref, offset, limit }` performs chunked reads shared by
  attachment preview and truncated tool output, capped at 1 MiB per response by
  default (`ServerConfig::max_artifact_read_bytes`).

### Resolution and provider boundary

- Providers accept only `MediaSource::Base64` and `MediaSource::Url`. URLs are
  passed through verbatim, never fetched by loom.
- `MediaSource::Artifact` is resolved at request-build time by the coding
  agent's `MediaMiddleware` using `BlobStore`, materializing it into
  `MediaSource::Base64`, then capability-gated with
  `loom_providers::validate_request_capabilities`. Both failures are terminal
  non-retryable errors (phase `setup`) emitted without calling the provider;
  the middleware sits outermost in the model-call chain (media → retry →
  built-in compaction → output budget → extension middlewares → provider), so
  provider crates never depend on `BlobStore`.
- Protocol `session/prompt` accepts only uploaded attachment refs (verified to
  exist in the blob store), never arbitrary URLs; only embedded or programmatic
  callers construct `Url` sources directly.
- The REPL accepts `@<path>` tokens for images and PDFs and stores them in the
  blob store as `MediaSource::Artifact` blocks.

### Provider media matrix

- Anthropic: images from Base64 and URL sources; `File` with
  `application/pdf` → base64 `document` block; nested `ToolResult` media is
  mapped; media inside an error tool result is split into a following user
  message (mirroring pi).
- OpenAI (Chat Completions): images from data-URI and URL sources; media in
  tool results is merged into a trailing user message (with the text-only
  placeholder `(see attached image)` when the tool result has no text); PDF
  files are unsupported.
- Audio and video encoding is unsupported in both adapters and returns the
  non-retryable `UnsupportedMedia` error; nothing is silently dropped or
  replaced with a placeholder.
- The provider catalog has `Modality::Video`; `validate_request_capabilities`
  uses `supports_input` as a hard gate over all media blocks including nested
  tool-result media. Builtin model entries still declare only Text and Image
  inputs.
- Per-adapter byte/type validation lives in `loom-providers/src/images.rs`:
  `MediaLimits` with `ANTHROPIC_MEDIA_LIMITS` (5 MiB images, PDF supported) and
  `OPENAI_MEDIA_LIMITS` (20 MiB images, no PDF).

### Accounting and budgets

- `loom-compaction` token estimates per media block: Image = 1200, Audio =
  2000, Video = 4000, File = 1000 (`media_token_estimate`), used by compaction
  and request estimation in `loom-compaction` and `loom-session`. Providers
  keep their own token-estimate constants in `loom-providers/src/tokens.rs` and
  add `TokenCounter` implementations (heuristic and Anthropic `count_tokens`).
- Context image budget defaults to 5 images via `[media] max_context_images`.
  `loom_session::{count_context_media, limit_context_media}` keeps the newest
  images and replaces older ones in the model-visible request projection with
  the text placeholder `"[image omitted: <media_type> <bytes> bytes; ref <id>]"`
  (ref = artifact id, `inline` for base64, or the URL; bytes = artifact bytes,
  estimated base64 decoded length, or 0). Other media kinds pass through, and
  raw session entries are never modified.
- No automatic resize/recompression: only byte-limit validation and a
  structured error when exceeded.
- `Read` returns a `Media` block for png/jpeg/gif/webp files, detecting MIME by
  content magic bytes first and extension as fallback, with a default 5 MiB
  limit (`[media] read_max_image_bytes`); over-limit returns a `ToolError`
  result.
- Micro-compaction truncates oversized text blocks in old tool results but
  preserves media blocks inside them.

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
`UnsupportedMedia` error makes the capability mismatch observable and lets
callers opt into any future downgrade policy explicitly.

**Automatic downscaling in this design.** Resizing requires image codec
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

## Consequences

- The contract is one media block across core, session v2, both providers and
  the app-server wire, at the cost of a custom `ContentBlock` deserializer that
  must keep accepting legacy `image` JSON.
- Removing `ContentBlock::Image` and the old `LoomError` shape was a breaking
  workspace-wide change; every crate and test migrated in the same change.
- Providers still encode provider quirks (Anthropic error-tool-result image
  split, OpenAI tool-result media hoisting); future providers must plug into the
  same matrix or fail with `UnsupportedMedia`.
- Content-addressed blobs without GC grow the workspace store until a future
  cleanup pass; acceptable while sessions are user-local.
- URL passthrough assumes the provider can fetch the URL; a provider that
  rejects URLs surfaces its own error, and the model cannot inspect URL content
  offline.
- Fixed per-block token estimates are approximations that will drift from real
  multimodal tokenizer costs; `loom-compaction` and `loom-providers` each keep a
  single constants module to adjust.
- The image context cap applies only to the model-visible projection, so the
  session log stays lossless while long sessions stop resending every old image.
- App-server `tool_end` events trim oversized tool text blocks to a 32 KiB
  head+tail preview (`TOOL_PREVIEW_BYTES`) so one tool result cannot overflow
  the frame limit; the full text stays in the session log/artifact store and is
  reachable through `artifact/read`.
- The 1000-line Rust file-size ratchet constrained where media/accounting code
  lives; media helpers moved into `loom-core`, `loom-artifacts` (`file.rs`),
  `loom-compaction`, `loom-providers/src/images.rs`,
  `loom-providers/src/tokens.rs`, `loom-session/src/media.rs`, and coding-agent
  `media.rs`/`attachments.rs`.

## Verification

- `crates/loom-core/tests/media_input.rs` covers media blocks, legacy
  deserialization, and `AgentInput` conversions;
  `crates/loom-artifacts/tests/output_budget.rs` covers blob-backed output
  budget.
- `crates/loom-providers/tests/provider_tokens.rs` covers token counters and
  `media_conformance.rs` covers provider media handling.
- `crates/loom-providers/tests/media_conformance.rs` covers the Anthropic and
  OpenAI media matrix, nested tool-result handling, unsupported media errors,
  and capability gating with wiremock fixtures.
- `crates/loom-session/tests/media.rs` and `microcompact.rs` cover context
  media counting/limiting and media-preserving micro-compaction; entry serde
  tests cover v2 schema compatibility.
- `crates/loom-coding-agent/tests/image_read.rs`, `media_pipeline.rs`, and
  `attachments.rs` cover Read image blocks, artifact resolution/capability
  gating, and `@path` REPL attachments.
- `crates/loom-app-server/tests/attachments.rs` covers upload begin/chunk/commit/
  abort limits, idempotency, sha256 checks, commit-through-blob-store, and
  `artifact/read` slicing.

## Deferred

- Audio and video encoding in provider adapters.
- Automatic image resize/recompression.
- Blob garbage collection.
- Provider-side URL fetching (URLs are passthrough only).
