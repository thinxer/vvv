//! Run the real CLI with an isolated workspace and a recording user manager.
use anyhow::Result;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};
use vvv::{ProfileKind, SessionSpec};

pub struct Fixture(pub PathBuf, Option<&'static str>);

impl Fixture {
    pub fn new(case: &str, command: Option<&'static str>) -> Result<Self> {
        let root =
            std::env::current_dir()?.join(format!("target/cli-{}-{case}", std::process::id()));
        fs::create_dir_all(root.join(".local"))?;
        let f = Self(root, command);
        for exe in ["systemctl", "journalctl", "loginctl", "vvv-vnc", "vvv-rdp"] {
            let path = f.0.join(exe);
            fs::write(
                &path,
                r#"#!/bin/sh
echo "${0##*/} $*" >> "$VVV_ROOT/calls"
if [ "$2" = is-active ]; then
    test -e "$VVV_ROOT/active"
    exit $?
fi
if [ "$2" = show ] && [ "$3" = -p ]; then
    echo loaded
elif [ "$2" = show ]; then
    echo 'LoadState=loaded
ActiveState=active
SubState=running
MainPID=1234
UnitFileState=enabled
StatusText=Listening on 127.0.0.1:4567'
fi
"#,
            )?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(f)
    }

    pub fn session(&self, name: &str) -> Result<PathBuf> {
        let dir = self.0.join(".local/sessions").join(name);
        fs::create_dir_all(dir.join("logs"))?;
        SessionSpec::for_profile(name, ProfileKind::Kde).save(&dir.join("session.conf"))?;
        Ok(dir)
    }

    pub fn command(&self, args: &[&str]) -> Result<Command> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vvv"));
        cmd.env_clear()
            .current_dir(&self.0)
            .env("VVV_ROOT", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("VVV_VNC_BIN", self.0.join("vvv-vnc"))
            .env("VVV_RDP_BIN", self.0.join("vvv-rdp"))
            .env(
                "PATH",
                std::env::join_paths([self.0.as_path(), "/usr/bin".as_ref()])?,
            )
            .args(self.1)
            .args(args);
        Ok(cmd)
    }

    pub fn invoke(&self, args: &[&str]) -> Result<Output> {
        Ok(self.command(args)?.output()?)
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        let output = self.invoke(args)?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    pub fn calls(&self) -> Result<String> {
        Ok(fs::read_to_string(self.0.join("calls"))?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
