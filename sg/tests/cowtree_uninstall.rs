use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use uuid::Uuid;

struct Install(PathBuf);

impl Install {
    fn new() -> Self {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir_all(root.join("bin")).unwrap();
        let this = Install(root);
        fs::create_dir_all(this.unit("")).unwrap();
        for name in ["timer", "service"] {
            fs::write(this.unit(name), "# Managed by cowtree\n").unwrap();
        }
        symlink(env!("CARGO_BIN_EXE_cowtree"), this.0.join("bin/git")).unwrap();
        let ctl = this.0.join("bin/systemctl");
        fs::write(
            &ctl,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HOME/calls\"\n[ \"$2\" != \"$FAIL\" ]\n",
        )
        .unwrap();
        fs::set_permissions(ctl, fs::Permissions::from_mode(0o755)).unwrap();
        this
    }

    fn unit(&self, kind: &str) -> PathBuf {
        let dir = self.0.join("config/systemd/user");
        if kind.is_empty() {
            dir
        } else {
            dir.join(format!("cowtree-repair.{kind}"))
        }
    }

    fn uninstall(&self, fail: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cowtree"))
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.0.join("bin"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("FAIL", fail)
            .args(["uninstall", "--user-service", "--shim-dir"])
            .arg(self.0.join("bin"))
            .output()
            .unwrap()
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn foreign_units_preserve_the_shim_and_other_units() {
    for dangling in [false, true] {
        let i = Install::new();
        let service = i.unit("service");
        fs::remove_file(&service).unwrap();
        if dangling {
            symlink("missing", &service).unwrap();
        } else {
            fs::write(&service, "user unit").unwrap();
        }
        let result = i.uninstall("");
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("foreign unit"));
        assert!(i.0.join("bin/git").is_symlink());
        assert!(i.unit("timer").is_file());
        assert!(service.symlink_metadata().is_ok());
        assert!(!i.0.join("calls").exists());
    }
}

#[test]
fn failed_disable_can_be_retried_without_losing_either_integration() {
    let i = Install::new();
    assert!(!i.uninstall("disable").status.success());
    assert!(i.unit("service").is_file() && i.unit("timer").is_file());
    assert!(i.0.join("bin/git").is_symlink());
    let output = i.uninstall("");
    assert!(output.status.success(), "{:?}", output);
    assert!(!i.0.join("bin/git").is_symlink());
    assert!(!i.unit("service").exists() && !i.unit("timer").exists());
    let calls = fs::read_to_string(i.0.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 3);
    assert!(calls.ends_with("--user daemon-reload\n"));
    assert!(i.uninstall("disable").status.success());
    assert_eq!(fs::read_to_string(i.0.join("calls")).unwrap(), calls);
}

#[test]
fn foreign_shim_prevents_disabling_the_user_timer() {
    let i = Install::new();
    let shim = i.0.join("bin/git");
    fs::remove_file(&shim).unwrap();
    fs::write(&shim, "custom").unwrap();
    assert!(!i.uninstall("").status.success());
    assert_eq!(fs::read_to_string(&shim).unwrap(), "custom");
    assert!(i.unit("service").is_file() && i.unit("timer").is_file());
    assert!(!i.0.join("calls").exists());
}

#[test]
fn retry_finishes_a_failed_daemon_reload_before_removing_the_shim() {
    let i = Install::new();
    assert!(!i.uninstall("daemon-reload").status.success());
    assert!(!i.unit("timer").exists() && !i.unit("service").exists());
    assert!(i.0.join("bin/git").is_symlink());
    assert!(i.uninstall("").status.success());
    let calls = fs::read_to_string(i.0.join("calls")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "--user disable --now cowtree-repair.timer",
            "--user daemon-reload",
            "--user daemon-reload"
        ]
    );
    assert!(!i.0.join("bin/git").is_symlink());
    assert_eq!(fs::read_dir(i.unit("")).unwrap().count(), 0);
}

#[test]
fn a_replacement_during_systemctl_is_preserved() {
    let i = Install::new();
    fs::write(i.0.join("bin/systemctl"), "#!/bin/sh\nprintf 'personal unit' > \"$XDG_CONFIG_HOME/systemd/user/cowtree-repair.service\"\n").unwrap();
    assert!(!i.uninstall("").status.success());
    assert!(i.unit("timer").exists());
    assert_eq!(
        fs::read_to_string(i.unit("service")).unwrap(),
        "personal unit"
    );
    assert!(i.0.join("bin/git").is_symlink());
}
