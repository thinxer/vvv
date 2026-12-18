mod common;

use anyhow::Result;
use common::Fixture;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    thread,
};
use vvv::SessionSpec;

#[test]
fn mux_is_default_and_installs_only_selected_units() -> Result<()> {
    let f = Fixture::new("mux", Some("streamer"))?;
    let units = f.0.join("config/systemd/user");
    let vnc = units.join("vvv-mux-vnc.service");
    let rdp = units.join("vvv-mux-rdp.service");
    f.run(&["restart", "--rdp"])?;
    assert!(!vnc.exists());
    let unit = fs::read_to_string(&rdp)?;
    assert!(unit.contains("--mux --listen 127.0.0.1:3389"));
    assert!(!unit.contains("--dev-login"));
    assert!(unit.contains("Type=notify"));
    assert!(unit.contains("WantedBy=default.target"));
    assert!(
        f.calls()?
            .ends_with("systemctl --user restart vvv-mux-rdp.service\n")
    );

    let conf = f.0.join(".local/mux.conf");
    assert!(conf.exists());
    let settings = "vnc.listen = \"[::]:5900\"\nvnc.media_port = 15902\nrdp.listen = [::]:3389\n";
    fs::write(&conf, settings)?;
    let result = f.invoke(&["start"])?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("dev_login"));
    assert!(!vnc.exists());
    assert_eq!(fs::read_to_string(&rdp)?, unit);

    fs::write(&conf, format!("{settings}dev_login = true\n"))?;
    f.run(&["enable", "--now"])?;
    assert!(
        fs::read_to_string(&vnc)?
            .contains("--mux --listen [::]:5900 --media-port 15902 --dev-login")
    );
    assert!(fs::read_to_string(&rdp)?.contains("--mux --listen [::]:3389 --dev-login"));
    assert!(
        f.calls()?
            .contains("systemctl --user enable --now vvv-mux-vnc.service vvv-mux-rdp.service")
    );
    f.run(&["start"])?;
    f.run(&["disable", "--rdp"])?;
    f.run(&["stop", "--vnc"])?;
    f.run(&["logs", "--vnc", "-f", "-n", "17"])?;
    let calls = f.calls()?;
    assert_eq!(calls.matches("daemon-reload").count(), 2);
    assert!(calls.contains("--user start vvv-mux-vnc.service vvv-mux-rdp.service"));
    assert!(calls.contains("--user disable vvv-mux-rdp.service"));
    assert!(calls.contains("--user stop vvv-mux-vnc.service"));
    assert!(calls.contains("journalctl --user --no-pager -u vvv-mux-vnc.service -f -n 17"));
    Ok(())
}

#[test]
fn overview_and_offline_direct_autostart_are_independent_of_mux() -> Result<()> {
    let f = Fixture::new("offline", Some("streamer"))?;
    let first = f.session("one")?;
    let second = f.session("two")?;
    let overview = f.run(&[])?;
    assert!(overview.contains("127.0.0.1:4567"));
    assert!(overview.contains("one") && overview.contains("two"));
    assert!(!f.0.join(".local/mux.conf").exists());
    let status = f.run(&["status", "--rdp"])?;
    assert!(status.contains("mux") && !status.contains("one") && !status.contains("vnc"));
    let calls = f.calls()?;
    f.run(&["disable", "--rdp", "one", "two"])?;
    for dir in [&first, &second] {
        let spec = SessionSpec::load(&dir.join("session.conf"))?;
        assert!(spec.vnc.enabled && !spec.rdp.enabled);
    }
    f.run(&["enable", "--now", "--rdp", "one"])?;
    assert!(SessionSpec::load(&first.join("session.conf"))?.rdp.enabled);
    let status = f.run(&["status", "--rdp", "two"])?;
    assert!(status.contains("disabled") && status.contains("stopped"));
    fs::write(second.join("logs/rdp.log"), "old\nnew\n")?;
    assert_eq!(f.run(&["logs", "--rdp", "two", "-n", "1"])?, "new\n");
    assert_eq!(calls, f.calls()?);
    Ok(())
}

#[test]
fn overview_keeps_available_rows_when_one_target_fails() -> Result<()> {
    let f = Fixture::new("partial", Some("streamer"))?;
    f.session("ok")?;
    let broken = f.session("broken")?;
    fs::write(broken.join("session.conf"), "not a session")?;
    fs::write(
        f.0.join("systemctl"),
        "#!/bin/sh\necho offline >&2\nexit 1\n",
    )?;
    let overview = f.invoke(&[])?;
    assert!(overview.status.success());
    assert!(String::from_utf8_lossy(&overview.stdout).contains("ok "));
    let warnings = String::from_utf8_lossy(&overview.stderr);
    assert!(warnings.contains("broken") && warnings.contains("offline"));
    assert!(!f.invoke(&["status"])?.status.success());
    assert!(!f.invoke(&["status", "broken"])?.status.success());
    Ok(())
}

#[test]
fn live_direct_actions_reuse_supervisor_protocol() -> Result<()> {
    let f = Fixture::new("live", Some("streamer"))?;
    let dir = f.session("arch-gnome")?;
    let conf = dir.join("session.conf");
    let saved = fs::read(&conf)?;
    let mut lock = fs::File::create(dir.join("supervisor.lock"))?;
    lock.lock()?;
    writeln!(lock, "{}", std::process::id())?;
    let listener = UnixListener::bind(dir.join("control.sock"))?;
    let server = thread::spawn(move || {
        for (expected, reply) in [
            ("restart rdp", "rdp: restarted"),
            ("stop all", "stopped"),
            ("start vnc", "vnc: started"),
            (
                "status vnc",
                "vnc=running pid=123 listen=[::]:5990 media_port=5992",
            ),
        ] {
            let (mut peer, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&peer).read_line(&mut line).unwrap();
            assert_eq!(line, format!("STREAMER {expected}\n"));
            writeln!(peer, "OK 1\n{reply}").unwrap();
        }
    });
    f.run(&["restart", "--rdp", "arch-gnome"])?;
    assert_eq!(fs::read(&conf)?, saved);
    f.run(&["disable", "--vnc", "arch-gnome"])?;
    f.run(&["disable", "--now", "arch-gnome"])?;
    f.run(&["enable", "--now", "--vnc", "arch-gnome"])?;
    let status = f.run(&["status", "--vnc", "arch-gnome"])?;
    assert!(status.contains("running") && status.contains("123") && status.contains("enabled"));
    server.join().unwrap();
    let spec = SessionSpec::load(&conf)?;
    assert!(spec.vnc.enabled && !spec.rdp.enabled);
    assert!(!f.0.join("calls").exists());
    Ok(())
}

#[test]
fn reject_old_order_conflicting_protocols_and_misplaced_now() -> Result<()> {
    let f = Fixture::new("syntax", Some("streamer"))?;
    for args in [
        &["one", "restart", "rdp"][..],
        &["one"],
        &["restart", "--vnc", "--rdp"],
        &["stop", "--now"],
        &["logs", "--now"],
    ] {
        assert_eq!(f.invoke(args)?.status.code(), Some(2), "{args:?}");
    }
    assert!(!f.0.join("calls").exists());
    Ok(())
}
