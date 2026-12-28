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

    // 6. `--invite` mints a `gander://invite/...` URI, and clicking it non-interactively
    //    queues it for confirmation rather than auto-adding to config.toml.
    let inv_out = Command::new(gander_bin())
        .args(["--invite", "bob"])
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(inv_out.status.success());
    let invite_uri = String::from_utf8(inv_out.stdout).unwrap().trim().to_string();
    assert!(invite_uri.starts_with("gander://invite/"));

    let tmp_c = TempDir::new().unwrap();
    let click_out = Command::new(gander_bin())
        .arg(&invite_uri)
        .env("XDG_CONFIG_HOME", tmp_c.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_c.path().join("data"))
        .env("XDG_RUNTIME_DIR", tmp_c.path().join("run"))
        .output()
        .unwrap();
    assert!(
        click_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&click_out.stderr)
    );
    let queued = std::fs::read_to_string(
        tmp_c.path().join("cfg/gander/pending_uri_invites.json"),
    )
    .unwrap();
    assert!(queued.contains(&invite_uri));
    assert!(
        !tmp_c.path().join("cfg/gander/config.toml").exists(),
        "non-interactive link click must queue for confirmation without auto-adding contact"
    );

    // 7. Explicit `--join <uri>` saves contact + pending token immediately.
    let join_out = Command::new(gander_bin())
        .args(["--join", &invite_uri])
        .env("XDG_CONFIG_HOME", tmp_c.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_c.path().join("data"))
        .output()
        .unwrap();
    assert!(join_out.status.success());
    let cfg_c = std::fs::read_to_string(tmp_c.path().join("cfg/gander/config.toml")).unwrap();
    assert!(cfg_c.contains(&peer_a));
    assert!(cfg_c.contains("pending_invite_token"));

    // 8. `--invite` rejects unknown flags instead of minting an invite with alias "--bogus",
    //    and `--join <new_uri>` updates the pending token on an existing contact.
    let inv_bad = Command::new(gander_bin())
        .args(["--invite", "--bogus"])
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(!inv_bad.status.success());

    let inv_out2 = Command::new(gander_bin())
        .args(["--invite", "bob2"])
        .env("XDG_CONFIG_HOME", tmp_a.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_a.path().join("data"))
        .output()
        .unwrap();
    assert!(inv_out2.status.success());
    let invite_uri2 = String::from_utf8(inv_out2.stdout)
        .unwrap()
        .trim()
        .to_string();
    let join_existing = Command::new(gander_bin())
        .args(["--join", &invite_uri2])
        .env("XDG_CONFIG_HOME", tmp_c.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp_c.path().join("data"))
        .output()
        .unwrap();
    assert!(
        join_existing.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&join_existing.stderr)
    );

    // 9. On Unix, `--id` works without `HOME` when all `XDG_*` dirs are explicitly set.
    #[cfg(not(target_os = "windows"))]
    {
        let tmp_no_home = TempDir::new().unwrap();
        let no_home = Command::new(gander_bin())
            .arg("--id")
            .env_remove("HOME")
            .env("XDG_CONFIG_HOME", tmp_no_home.path().join("cfg"))
            .env("XDG_DATA_HOME", tmp_no_home.path().join("data"))
            .env("XDG_RUNTIME_DIR", tmp_no_home.path().join("run"))
            .output()
            .unwrap();
        assert!(
            no_home.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&no_home.stderr)
        );
    }
}

#[test]
fn headless_exits_cleanly_on_stdin_eof() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new().unwrap();
    let mut child = Command::new(gander_bin())
        .args(["--headless", "--no-relay", "--no-n0", "--no-mdns"])
        .env("XDG_CONFIG_HOME", tmp.path().join("cfg"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .env("XDG_RUNTIME_DIR", tmp.path().join("run"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("gander --headless hung on stdin EOF");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "headless exited with {status}");
}
