use std::process::Command;
use tempfile::TempDir;

fn gander_bin() -> &'static str {
    env!("CARGO_BIN_EXE_gander")
}

#[test]
fn cli_id_add_and_contacts_roundtrip() {
    let tmp_a = TempDir::new().unwrap();
    let tmp_b = TempDir::new().unwrap();

    // 1. `--help` succeeds and lists multi-contact flags.
    let help = Command::new(gander_bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8(help.stdout).unwrap();
    assert!(help_out.contains("--add"));
    assert!(help_out.contains("--contacts"));
    assert!(help_out.contains("--id"));

    // 2. `--id` creates persistent secret.key and prints stable EndpointId.
    let id_a1 = Command::new(gander_bin())
        .arg("--id")
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(id_a1.status.success());
    let peer_a = String::from_utf8(id_a1.stdout).unwrap().trim().to_string();
    assert!(!peer_a.is_empty());

    let id_a2 = Command::new(gander_bin())
        .arg("--id")
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(id_a2.status.success());
    assert_eq!(
        String::from_utf8(id_a2.stdout).unwrap().trim(),
        peer_a.as_str()
    );

    // 3. `--add <id> <alias>` on Peer B saves Peer A into Peer B's config.toml.
    let add_ok = Command::new(gander_bin())
        .args(["--add", &peer_a, "alice"])
        .env("XDG_CONFIG_HOME", tmp_b.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_b.path().join("data"))
        .output()
        .unwrap();
    assert!(
        add_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_ok.stderr)
    );
    let cfg_contents =
        std::fs::read_to_string(tmp_b.path().join("cfg/gander/config.toml")).unwrap();
    assert!(cfg_contents.contains(&peer_a));
    assert!(cfg_contents.contains("alice"));

    // 4. `--contacts` lists the saved alias and EndpointId.
    let contacts = Command::new(gander_bin())
        .arg("--contacts")
        .env("XDG_CONFIG_HOME", tmp_b.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_b.path().join("data"))
        .output()
        .unwrap();
    assert!(contacts.status.success());
    let contacts_out = String::from_utf8(contacts.stdout).unwrap();
    assert!(contacts_out.contains("alice"));
    assert!(contacts_out.contains(&peer_a));

    // 5. `--add` rejects invalid EndpointIds and adding own EndpointId.
    let add_bad = Command::new(gander_bin())
        .args(["--add", "not-a-valid-endpoint-id"])
        .env("XDG_CONFIG_HOME", tmp_b.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_b.path().join("data"))
        .output()
        .unwrap();
    assert!(!add_bad.status.success());

    let add_self = Command::new(gander_bin())
        .args(["--add", &peer_a, "myself"])
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(!add_self.status.success());
}
