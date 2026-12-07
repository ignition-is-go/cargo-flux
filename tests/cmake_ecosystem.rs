use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Fixture {
    root: PathBuf,
    _directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("flux-cmake-")
            .tempdir()
            .unwrap();
        let root = directory.path().to_path_buf();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.27)\nproject(hyprcolumns VERSION 0.1.0 LANGUAGES CXX)\nadd_subdirectory(src)\n",
        )
        .unwrap();
        fs::write(
            root.join("src/CMakeLists.txt"),
            "add_library(hyprcolumns SHARED main.cpp)\n",
        )
        .unwrap();
        fs::write(
            root.join("flux.toml"),
            r#"
[tasks.build]
autoapply = "all"
cmake = ["sh", "-c", "pwd > built.txt"]
"#,
        )
        .unwrap();
        let fixture = Self {
            root,
            _directory: directory,
        };
        for args in [
            &["init", "--quiet"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
            &["add", "."],
            &["commit", "--quiet", "-m", "base"],
        ] {
            let status = Command::new("git")
                .args(args)
                .current_dir(&fixture.root)
                .status()
                .unwrap();
            assert!(status.success());
        }
        fixture
    }

    fn success(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-flux"))
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

#[test]
fn cmake_only_repo_is_graphed_built_and_stamped() {
    let f = Fixture::new();

    let graph = f.success(&["graph"]);
    assert!(graph.contains("hyprcolumns [cmake]"), "{graph}");

    f.success(&["run", "build"]);
    let built = fs::read_to_string(f.root.join("built.txt")).unwrap();
    assert_eq!(
        fs::canonicalize(built.trim()).unwrap(),
        fs::canonicalize(&f.root).unwrap()
    );

    f.success(&["stamp", "1.4.0-rc.2"]);
    assert_eq!(
        fs::read_to_string(f.root.join("CMakeLists.txt")).unwrap(),
        "cmake_minimum_required(VERSION 3.27)\nproject(hyprcolumns VERSION 1.4.0 LANGUAGES CXX)\nadd_subdirectory(src)\n"
    );
}
