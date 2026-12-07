use crate::manifest::{Ecosystem, PackageId, RawPackage};
use crate::plugins::{ManifestPlugin, is_ignored_path};
use anyhow::{Context, Result};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

pub(crate) struct CmakePlugin;

impl ManifestPlugin for CmakePlugin {
    fn name(&self) -> &'static str {
        "cmake"
    }

    fn discover_manifests(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut manifests = Vec::new();
        collect_manifests(root, &mut manifests)?;
        manifests.sort();
        Ok(manifests)
    }

    fn parse_manifest(&self, path: &Path) -> Result<RawPackage> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read manifest {}", path.display()))?;
        let project = CmakeProject::parse(&content)
            .with_context(|| format!("no project() command in {}", path.display()))?;

        Ok(RawPackage {
            cargo_publishable: false,
            id: PackageId::new(Ecosystem::Cmake, &project.name),
            name: project.name,
            ecosystem: Ecosystem::Cmake,
            manifest_path: path.to_path_buf(),
            js_package_manager: None,
            task_opt_ins: Default::default(),
            bridged_dependencies: Vec::new(),
            declared_dependencies: Vec::new(),
            warned_declared_dependencies: Vec::new(),
        })
    }
}

fn collect_manifests(dir: &Path, manifests: &mut Vec<PathBuf>) -> Result<()> {
    if is_ignored_path(dir) || dir.join("CMakeCache.txt").exists() {
        return Ok(());
    }
    let manifest = dir.join("CMakeLists.txt");
    if manifest.is_file() {
        let content = fs::read_to_string(&manifest)
            .with_context(|| format!("failed to read manifest {}", manifest.display()))?;
        if CmakeProject::parse(&content).is_some() {
            manifests.push(manifest);
        }
    }
    let entries =
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_dir() || matches!(name.to_str(), Some("build" | "_deps")) {
            continue;
        }
        collect_manifests(&entry.path(), manifests)?;
    }
    Ok(())
}

/// The first top-level `project(...)` command of a CMakeLists.txt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CmakeProject {
    pub(crate) name: String,
    /// Byte span of the literal VERSION argument, without quotes.
    pub(crate) version_span: Option<Range<usize>>,
}

impl CmakeProject {
    pub(crate) fn parse(content: &str) -> Option<Self> {
        let mut scanner = Scanner {
            src: content,
            pos: 0,
        };
        loop {
            scanner.skip_trivia();
            let identifier = scanner.identifier()?;
            scanner.skip_spaces();
            if !scanner.eat('(') {
                continue;
            }
            let args = scanner.arguments()?;
            if !identifier.eq_ignore_ascii_case("project") {
                continue;
            }
            let name = content[args.first()?.clone()].to_string();
            let version_span = args
                .windows(2)
                .find(|pair| &content[pair[0].clone()] == "VERSION")
                .map(|pair| pair[1].clone())
                .filter(|span| !content[span.clone()].contains('$'));
            return Some(Self { name, version_span });
        }
    }

    pub(crate) fn version<'a>(&self, content: &'a str) -> Option<&'a str> {
        self.version_span.clone().map(|span| &content[span])
    }
}

/// CMake's project(VERSION) accepts only numeric components, so a semver
/// prerelease or build suffix is dropped.
pub(crate) fn cmake_version(version: &str) -> &str {
    version.split(['-', '+']).next().unwrap_or(version)
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eat(&mut self, ch: char) -> bool {
        if self.peek() == Some(ch) {
            self.pos += ch.len_utf8();
            true
        } else {
            false
        }
    }

    fn skip_spaces(&mut self) {
        while self.peek().is_some_and(|ch| ch == ' ' || ch == '\t') {
            self.pos += 1;
        }
    }

    /// Skips whitespace, comments, and any token that cannot start a command.
    fn skip_trivia(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == '#' {
                self.comment();
            } else if ch.is_ascii_alphabetic() || ch == '_' {
                return;
            } else {
                self.pos += ch.len_utf8();
            }
        }
    }

    fn comment(&mut self) {
        self.pos += 1;
        if let Some(close) = self.bracket_close() {
            self.pos = self.src[self.pos..]
                .find(&close)
                .map_or(self.src.len(), |offset| self.pos + offset + close.len());
            return;
        }
        self.pos = self
            .rest()
            .find('\n')
            .map_or(self.src.len(), |n| self.pos + n);
    }

    /// Consumes a bracket opener `[==[` and returns its closer `]==]`.
    fn bracket_close(&mut self) -> Option<String> {
        let rest = self.rest().strip_prefix('[')?;
        let equals = rest.len() - rest.trim_start_matches('=').len();
        rest[equals..].strip_prefix('[')?;
        self.pos += equals + 2;
        Some(format!("]{}]", "=".repeat(equals)))
    }

    fn identifier(&mut self) -> Option<&'a str> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            self.pos += 1;
        }
        (self.pos > start).then(|| &self.src[start..self.pos])
    }

    /// Reads the arguments after `(` through the matching `)`, returning the
    /// span of each argument's value.
    fn arguments(&mut self) -> Option<Vec<Range<usize>>> {
        let mut args = Vec::new();
        let mut depth = 0usize;
        loop {
            let ch = self.peek()?;
            match ch {
                ')' if depth == 0 => {
                    self.pos += 1;
                    return Some(args);
                }
                '(' | ')' => {
                    depth = if ch == '(' { depth + 1 } else { depth - 1 };
                    self.pos += 1;
                }
                '#' => self.comment(),
                '"' => {
                    self.pos += 1;
                    let start = self.pos;
                    loop {
                        match self.peek()? {
                            '\\' => {
                                self.pos += 1 + self.src[self.pos + 1..].chars().next()?.len_utf8()
                            }
                            '"' => break,
                            other => self.pos += other.len_utf8(),
                        }
                    }
                    args.push(start..self.pos);
                    self.pos += 1;
                }
                '[' if let Some(close) = self.bracket_close() => {
                    let start = self.pos;
                    let end = start + self.rest().find(&close)?;
                    args.push(start..end);
                    self.pos = end + close.len();
                }
                ch if ch.is_whitespace() => self.pos += ch.len_utf8(),
                _ => {
                    let start = self.pos;
                    while self.peek().is_some_and(|ch| {
                        !ch.is_whitespace() && !matches!(ch, '(' | ')' | '#' | '"')
                    }) {
                        self.pos += self.peek()?.len_utf8();
                    }
                    args.push(start..self.pos);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(content: &str) -> Option<&str> {
        CmakeProject::parse(content)?.version(content)
    }

    #[test]
    fn parses_multiline_project_with_comments_and_keywords() {
        let content = "cmake_minimum_required(VERSION 3.20)\n# project(decoy VERSION 9.9)\nPROJECT(\n  hyprcolumns # the name\n  VERSION 0.1.0\n  DESCRIPTION \"a (plugin)\"\n  LANGUAGES CXX)\n";
        let project = CmakeProject::parse(content).unwrap();
        assert_eq!(project.name, "hyprcolumns");
        assert_eq!(project.version(content), Some("0.1.0"));
    }

    #[test]
    fn parses_quoted_name_and_quoted_version() {
        let content = "project(\"my app\" VERSION \"1.2\")";
        let project = CmakeProject::parse(content).unwrap();
        assert_eq!(project.name, "my app");
        assert_eq!(project.version(content), Some("1.2"));
    }

    #[test]
    fn skips_bracket_comments_and_other_commands() {
        let content =
            "#[==[ project(decoy VERSION 1) ]==]\nset(X [[project(nope)]])\nproject(real)";
        let project = CmakeProject::parse(content).unwrap();
        assert_eq!(project.name, "real");
        assert_eq!(project.version_span, None);
    }

    #[test]
    fn missing_project_is_not_a_package() {
        assert_eq!(CmakeProject::parse("add_library(foo foo.cpp)\n"), None);
    }

    #[test]
    fn variable_version_is_not_a_literal() {
        assert_eq!(version("project(app VERSION ${APP_VERSION})"), None);
    }

    #[test]
    fn cmake_version_drops_prerelease_and_build() {
        assert_eq!(cmake_version("1.2.3-beta.1"), "1.2.3");
        assert_eq!(cmake_version("1.2.3+build.5"), "1.2.3");
        assert_eq!(cmake_version("1.2.3"), "1.2.3");
    }

    #[test]
    fn discovery_skips_build_trees_and_subdirectories_without_project() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "CMakeLists.txt",
            "project(top VERSION 1.0)\nadd_subdirectory(src)\n",
        );
        write("src/CMakeLists.txt", "add_library(top lib.cpp)\n");
        write("tools/gen/CMakeLists.txt", "project(gen)\n");
        write("build/_deps/dep/CMakeLists.txt", "project(dep)\n");
        write("out/CMakeCache.txt", "");
        write("out/sub/CMakeLists.txt", "project(cached)\n");

        let manifests = CmakePlugin.discover_manifests(root).unwrap();
        assert_eq!(
            manifests,
            vec![
                root.join("CMakeLists.txt"),
                root.join("tools/gen/CMakeLists.txt")
            ]
        );
    }
}
