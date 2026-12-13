use std::{env, fs, process::Command};

#[test]
fn network_preflight_checks_overrides_before_saving_or_starting() -> anyhow::Result<()> {
    let root = env::temp_dir().join(format!("vvv-net-preflight-{}", std::process::id()));
    let session = root.join(".local/sessions/demo");
    let conf = session.join("session.conf");
    let saved = "name = demo\nnet.backend = passt\nnet.tcp_ports = ~22\n";
    fs::create_dir(&root)?;
    fs::create_dir_all(&session)?;
    fs::write(&conf, saved)?;

    let error = |args: &[&str]| -> anyhow::Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_vvv"))
            .env_clear()
            .env("VVV_ROOT", &root)
            .env("PATH", root.join("empty"))
            .args(["up", "demo"])
            .args(args)
            .output()?;
        assert!(!output.status.success());
        assert_eq!(fs::read_to_string(&conf)?, saved);
        Ok(String::from_utf8(output.stderr)?)
    };
    assert!(error(&[])?.contains("--tcp-ports none"));
    assert!(error(&["--tcp-ports", "1-3:22"])?.contains("port range lengths"));
    assert!(
        error(&[
            "--tcp-ports",
            "none",
            "--udp-ports",
            "1-256",
            "-p",
            "300:5/udp"
        ])?
        .contains("at most 256 listeners")
    );
    for flags in [
        vec!["--tcp-ports", "none"],
        vec!["-d", "--tcp-ports", "2222:22"],
    ] {
        let msg = error(&flags)?;
        assert!(
            msg.contains("missing vvv-net binary") && msg.contains("--no-net"),
            "{msg}"
        );
    }
    fs::remove_dir_all(root)?;
    Ok(())
}
