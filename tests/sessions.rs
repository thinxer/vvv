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
fn hugepages_are_opt_in_and_persist_until_disabled() -> Result<()> {
    let f = Fixture::new("hugepages", None)?;
    let conf = f.session("demo")?.join("session.conf");
    assert!(!SessionSpec::load(&conf)?.hugepages);
    f.run(&["up", "demo", "-d", "--no-net", "--hugepages"])?;
    assert!(SessionSpec::load(&conf)?.hugepages);
    f.run(&["up", "demo", "-d"])?;
    assert!(SessionSpec::load(&conf)?.hugepages);
    f.run(&["up", "demo", "-d", "--hugepages=false"])?;
    assert!(!SessionSpec::load(&conf)?.hugepages);
    Ok(())
}

#[test]
fn hugepages_can_be_enabled_for_saved_vmapple_guests() -> Result<()> {
    let f = Fixture::new("apple-hugepages", None)?;
    let conf = f.session("mac")?.join("session.conf");
    let mut spec = SessionSpec::for_vmapple("mac", f.0.join("apple"));
    // A saved CPU count survives changes to unrelated boot options.
    spec.cpus = 16;
    spec.net.enabled = false;
    spec.save(&conf)?;
    f.run(&["up", "mac", "-d", "--hugepages"])?;
    spec.hugepages = true;
    assert_eq!(SessionSpec::load(&conf)?, spec);
    Ok(())
}

#[test]
fn detached_session_keeps_the_explicit_c1_cache_with_the_worker() -> Result<()> {
    let f = Fixture::new("c1-cache", None)?;
    let dir = f.session("mac")?;
    let mut spec = SessionSpec::for_vmapple("mac", f.0.join("apple"));
    spec.net.enabled = false;
    spec.save(&dir.join("session.conf"))?;
    let args = ["up", "mac", "-d"];
    let worker = f.0.join("vvv-pvg");
    let cache = f.0.join("shared cache");
    let status = f
        .command(&args)?
        .env("VVV_PVG_BIN", &worker)
        .env("VVV_C1_CACHE", &cache)
        .status()?;
    assert!(status.success());
    let path = dir.join("systemd.env");
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains(&format!("VVV_PVG_BIN=\"{}\"", worker.display())));
    assert!(saved.contains(&format!("VVV_C1_CACHE=\"{}\"", cache.display())));
    f.run(&args)?;
    assert!(!fs::read_to_string(path)?.contains("VVV_C1_CACHE="));
    Ok(())
}

#[test]
fn start_uses_saved_sessions_without_replacing_the_environment() -> Result<()> {
    let f = Fixture::new("start", None)?;
    let dir = f.session("one")?;
    f.session("two")?;
    let env = dir.join("systemd.env");
    fs::write(&env, "CROSVM_BIN=/saved/crosvm\n")?;
    let conf = dir.join("session.conf");
    let saved = fs::read(&conf)?;
    f.run(&["start", "one", "two"])?;
    let calls = f.calls()?;
    for name in ["one", "two"] {
        assert!(calls.contains(&format!("systemctl --user start vvv@{name}.service")));
    }
    assert!(!calls.contains("--user enable") && !calls.contains("--user stop"));
    assert!(f.0.join("config/systemd/user/vvv@.service").is_file());
    assert_eq!(fs::read_to_string(&env)?, "CROSVM_BIN=/saved/crosvm\n");
    assert_eq!(fs::read(&conf)?, saved);
    Ok(())
}

#[test]
fn start_requires_a_matching_saved_session_before_touching_systemd() -> Result<()> {
    let f = Fixture::new("invalid", None)?;
    let dir = f.session("wrong")?;
    fs::write(dir.join("session.conf"), "name = other\n")?;
    for args in [
        &["start", "missing"][..],
        &["start", "wrong"],
        &["enable", "--now", "wrong"],
        &["disable", "--now", "missing"],
        &["start"],
        &["start", "--now", "wrong"],
    ] {
        assert!(!f.invoke(args)?.status.success(), "{args:?}");
    }
    assert!(!f.0.join(".local/sessions/missing").exists());
    assert!(!f.0.join("calls").exists());
    Ok(())
}

#[test]
fn only_now_changes_runtime_while_toggling_autostart() -> Result<()> {
    let f = Fixture::new("now", None)?;
    f.session("one")?;
    f.session("two")?;
    f.run(&["enable", "one"])?;
    f.run(&["disable", "one"])?;
    let before = f.calls()?;
    assert!(before.contains("--user enable vvv@one.service"));
    assert!(before.contains("--user disable vvv@one.service"));
    assert!(!before.contains("--user start") && !before.contains("--user stop"));

    f.run(&["enable", "--now", "one", "two"])?;
    fs::write(f.0.join("active"), "")?;
    f.run(&["disable", "one", "two", "--now"])?;
    let calls = f.calls()?;
    let calls = &calls[before.len()..];
    for name in ["one", "two"] {
        let mut lines = calls.lines();
        for verb in ["enable", "start", "disable", "stop"] {
            let expected = format!("systemctl --user {verb} vvv@{name}.service");
            assert!(lines.any(|line| line == expected), "{expected} in {calls}");
        }
    }
    Ok(())
}

#[test]
fn running_guest_is_preserved_on_start_and_gracefully_stopped_on_disable_now() -> Result<()> {
    let f = Fixture::new("foreground", None)?;
    let dir = f.session("demo")?;
    let mut lock = fs::File::create(dir.join("supervisor.lock"))?;
    lock.lock()?;
    writeln!(lock, "{}", std::process::id())?;
    assert!(f.run(&["start", "demo"])?.contains("already running"));
    f.run(&["enable", "--now", "demo"])?;
    assert!(f.calls()?.contains("--user enable vvv@demo.service"));
    assert!(!f.calls()?.contains("--user start"));

    let listener = UnixListener::bind(dir.join("control.sock"))?;
    let server = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&peer).read_line(&mut line).unwrap();
        assert_eq!(line, "STOP 25\n");
        writeln!(peer, "OK 0").unwrap();
    });
    assert!(
        f.run(&["disable", "--now", "demo"])?
            .contains("stopped demo")
    );
    server.join().unwrap();
    assert!(!f.calls()?.contains("--user stop"));
    Ok(())
}

#[test]
fn ps_shows_live_resources_and_ssh_while_status_keeps_listeners_and_ports() -> Result<()> {
    let f = Fixture::new("ps", None)?;
    for name in ["live", "offline"] {
        let conf = f.session(name)?.join("session.conf");
        let mut spec = SessionSpec::load(&conf)?;
        spec.cpus = 2;
        spec.mem_mib = 1536;
        spec.net.tcp_ports = Some("8080:80,::/2220-2223:20-23".into());
        spec.save(&conf)?;
    }
    let dir = f.0.join(".local/sessions/live");
    let mut lock = fs::File::create(dir.join("supervisor.lock"))?;
    lock.lock()?;
    writeln!(lock, "{}", std::process::id())?;
    let listener = UnixListener::bind(dir.join("control.sock"))?;
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut peer, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&peer).read_line(&mut line).unwrap();
            assert_eq!(line, "STATUS\n");
            writeln!(peer, "OK 3\nsession=live state=running uptime=125s cpus=6 mem_mib=8192\nvnc=running listen=[::]:5990\nrdp=stopped").unwrap();
        }
    });
    let ps = f.run(&["ps"])?;
    let rows: Vec<_> = ps
        .lines()
        .map(|s| s.split_whitespace().collect::<Vec<_>>())
        .collect();
    assert_eq!(
        rows[0],
        [
            "NAME", "STATE", "PROFILE", "CPUS", "MEMORY", "UPTIME", "SSH"
        ]
    );
    assert_eq!(
        rows[1],
        ["live", "running", "kde", "6", "8GiB", "2m5s", "[::1]:2222"]
    );
    assert_eq!(
        rows[2],
        ["offline", "stopped", "kde", "2", "1536MiB", "-", "-"]
    );
    assert!(!f.run(&["ps", "--running"])?.contains("offline"));
    let status = f.run(&["status", "live"])?;
    assert!(status.contains("vnc=running listen=[::]:5990"));
    assert!(status.contains("rdp=stopped"));
    assert!(status.contains("configured_ports=8080->80/tcp,::/2220-2223->20-23/tcp"));
    server.join().unwrap();
    Ok(())
}
