use std::{fs, path::Path, process::Command};

fn initialize(path: &Path) -> bool {
    let server = env!("CARGO_BIN_EXE_wccs-server");
    #[cfg(unix)]
    let mut command = {
        let mut sh = Command::new("sh");
        sh.args(["-c", "umask 000; exec \"$@\"", "test", server]);
        sh
    };
    #[cfg(not(unix))]
    let mut command = Command::new(server);
    command
        .arg("--init")
        .arg(path)
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn init_creates_private_files_and_preserves_existing_identity() {
    let root = std::env::temp_dir().join(format!("wccs-bootstrap-{}", wccs_protocol::token()));
    let directory = root.join("config");
    let config = directory.join("server.json");
    let access = directory.join("admin-access.json");
    assert!(!initialize(&access));
    assert!(!root.exists());
    assert!(initialize(&config));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (path, expected) in [
            (&root, 0o700),
            (&directory, 0o700),
            (&config, 0o600),
            (&access, 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                expected
            );
        }
    }
    let original = fs::read(&access).unwrap();
    fs::remove_file(&config).unwrap();
    assert!(!initialize(&config));
    assert!(!config.exists());
    assert!(fs::read(&access).unwrap() == original);
    fs::remove_dir_all(root).unwrap();
}
