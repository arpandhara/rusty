use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

pub struct Repo {
    _temp: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
}

impl Repo {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let home = temp.path().join("home");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(home.join(".rusty")).unwrap();
        let repo = Self {
            _temp: temp,
            root,
            home,
        };
        repo.run(&["init"]);
        repo
    }

    pub fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rusty"))
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("RUSTY_GLOBAL_IGNORE", "")
            .env("RUSTY_KG", "0")
            .args(args)
            .output()
            .unwrap()
    }

    pub fn run(&self, args: &[&str]) {
        let out = self.command(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn refuse(&self, args: &[&str], reason: &str) {
        let out = self.command(args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && error.contains(reason),
            "{args:?}: {error}"
        );
    }

    pub fn put(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.root.join(path)).unwrap()
    }

    pub fn stage(&self, path: &str, data: &str) {
        self.put(path, data);
        self.run(&["add", path]);
    }

    pub fn base(&self) {
        self.stage("keep", "base");
        self.stage("file", "base");
        self.run(&["commit", "-m", "base"]);
        self.run(&["branch", "topic"]);
    }
}
