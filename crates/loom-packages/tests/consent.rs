mod support;

use std::fs;

use loom_packages::{
    Consent, InstallOptions, PackageConfig, PackageError, PackageManager, PackageScope,
};
use tempfile::TempDir;

use support::{local_spec, write_package};

fn manager(temp: &TempDir) -> PackageManager {
    PackageManager::new(PackageConfig::new(
        temp.path().join("config"),
        temp.path().join("workspace"),
    ))
}

fn package_dir(temp: &TempDir, name: &str, version: &str) -> std::path::PathBuf {
    temp.path().join("config/packages").join(name).join(version)
}

fn lock_text(temp: &TempDir) -> String {
    fs::read_to_string(temp.path().join("config/packages.lock")).unwrap()
}

#[tokio::test]
async fn update_adding_capability_requires_consent_and_succeeds_with_it() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    // Publish a new version that also requests `session:write`.
    write_package(
        &source,
        "demo",
        "1.1.0",
        &["tool:register", "session:write"],
    );

    let error = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap_err();
    match &error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(added, &vec!["session:write".to_string()]);
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert_eq!(error.kind(), loom_core::ErrorKind::Permission);

    // Existing install and lockfile are untouched.
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.1.0").exists());
    let listed = manager.list().unwrap();
    assert_eq!(listed[0].version, "1.0.0");
    assert_eq!(listed[0].capabilities, vec!["tool:register"]);
    let old_lock = lock_text(&temp);

    // Partial approval (wrong token) still fails closed.
    let error = manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["other:capability"]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, PackageError::ConsentRequired { .. }));
    assert_eq!(lock_text(&temp), old_lock);

    // Approving the added token succeeds and records the new grant.
    let updated = manager
        .update(
            PackageScope::User,
            Some("demo"),
            &Consent::new().approve(["session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert_eq!(
        updated[0].capabilities,
        vec!["session:write", "tool:register"]
    );
    assert!(package_dir(&temp, "demo", "1.1.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.0.0").exists());
    let lock = fs::read_to_string(temp.path().join("config/packages.lock")).unwrap();
    assert!(lock.contains("\"1.1.0\""));
    assert!(lock.contains("session:write"));
}

#[tokio::test]
async fn update_without_new_capabilities_succeeds_without_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(
        &source,
        "demo",
        "1.0.0",
        &["tool:register", "session:write"],
    );
    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package(
        &source,
        "demo",
        "1.1.0",
        &["session:write", "tool:register"],
    );
    let updated = manager
        .update(PackageScope::User, None, &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].version, "1.1.0");
    assert!(package_dir(&temp, "demo", "1.1.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.0.0").exists());

    // Removing a capability also needs no consent and shrinks the grant.
    write_package(&source, "demo", "1.2.0", &["tool:register"]);
    let updated = manager
        .update(PackageScope::User, Some("demo"), &Consent::new())
        .await
        .unwrap();
    assert_eq!(updated[0].capabilities, vec!["tool:register"]);
    assert!(package_dir(&temp, "demo", "1.2.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.1.0").exists());
}

#[tokio::test]
async fn install_over_existing_lock_entry_requires_consent_for_added_caps() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/demo");
    write_package(&source, "demo", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    write_package(
        &source,
        "demo",
        "2.0.0",
        &["tool:register", "command:register", "session:write"],
    );
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new(),
        )
        .await
        .unwrap_err();
    match error {
        PackageError::ConsentRequired { added } => {
            assert_eq!(
                added,
                vec!["command:register".to_string(), "session:write".to_string()]
            );
        }
        other => panic!("expected ConsentRequired, got {other:?}"),
    }
    assert!(package_dir(&temp, "demo", "1.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "2.0.0").exists());

    // Approving only one of the two added tokens still fails closed.
    let error = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new().approve_added_capabilities(["session:write"]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, PackageError::ConsentRequired { .. }));

    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new()
                .approve_added_capabilities(["command:register", "session:write"]),
        )
        .await
        .unwrap();
    assert_eq!(locked.version, "2.0.0");
    assert_eq!(
        locked.capabilities,
        vec!["command:register", "session:write", "tool:register"]
    );
    assert!(package_dir(&temp, "demo", "2.0.0").is_dir());
    assert!(!package_dir(&temp, "demo", "1.0.0").exists());
    assert_eq!(manager.list().unwrap().len(), 1);
}

#[tokio::test]
async fn fresh_install_auto_grants_without_consent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source/fresh");
    write_package(&source, "fresh", "1.0.0", &["tool:register"]);
    let manager = manager(&temp);
    let locked = manager
        .install(
            PackageScope::User,
            &local_spec(&source),
            &InstallOptions::new().with_consent(Consent::new()),
        )
        .await
        .unwrap();
    assert_eq!(locked.capabilities, vec!["tool:register"]);
}
