//! Optional C/C++ compilation metadata. Commands are parsed as data only.
//!
//! `Database::load` reads the project root's `compile_commands.json`. A missing
//! file yields an empty database. Invalid entries produce numbered diagnostics
//! while valid configurations remain available in their original order.
//! Relative directories use the database location. Source and include paths
//! use each entry's working directory and are normalized lexically.
//!
//! The parser prefers `arguments` and accepts POSIX-style quotes and escapes in
//! `command`. It records `-x` and `-std=` language hints, ordered `-I`, `-iquote`,
//! `-isystem` and `-idirafter` paths, and `-D`/`-U` operations. Response files and
//! shell operators are unsupported. Flags and defines alone cannot implement
//! preprocessing, template instantiation or compiler-grade semantic resolution.
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::graph::normalize_path;
use crate::path_policy::read_regular_file;

#[derive(Debug, Default)]
pub struct Database {
    pub fingerprint: Option<blake3::Hash>,
    pub entries: BTreeMap<PathBuf, Vec<Configuration>>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Configuration {
    pub directory: PathBuf,
    /// Explicit language hint. The caller supplies the extension-based fallback.
    pub language: Option<Language>,
    pub includes: Vec<(IncludeKind, PathBuf)>,
    pub macros: Vec<Macro>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    C,
    Cpp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IncludeKind {
    Quote,
    User,
    System,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Macro {
    Define(String),
    Undefine(String),
}

#[derive(Deserialize)]
struct Entry {
    directory: String,
    file: String,
    arguments: Option<Vec<String>>,
    command: Option<String>,
}

impl Database {
    /// Select the first valid configuration for each eligible source.
    pub(crate) fn select(&self, files: &[PathBuf]) -> BTreeMap<PathBuf, Configuration> {
        if self.entries.is_empty() {
            return BTreeMap::new();
        }
        files
            .iter()
            .filter_map(|path| {
                let ext = path.extension()?.to_str()?;
                super::c_family_is_cpp(ext, [] as [&str; 0])?;
                let absolute = normalize_path(&std::path::absolute(path).ok()?);
                let config = self.entries.get(&absolute)?.first()?;
                Some((path.clone(), config.clone()))
            })
            .collect()
    }

    pub(crate) fn fingerprint_hex(&self) -> Option<String> {
        self.fingerprint.map(|hash| hash.to_hex().to_string())
    }

    pub fn load(root: &Path) -> Self {
        let path = root.join("compile_commands.json");
        let mut database = Self::default();
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return database,
            Err(error) => database
                .diagnostics
                .push(format!("{}: {error}", path.display())),
            Ok(_) => {
                if let Err(error) = database.read(&path) {
                    database
                        .diagnostics
                        .push(format!("{}: {error:#}", path.display()));
                }
            }
        }
        for diagnostic in &database.diagnostics {
            tracing::warn!("{diagnostic}");
        }
        database
    }

    fn read(&mut self, path: &Path) -> Result<()> {
        let bytes = read_regular_file(path)?;
        self.fingerprint = Some(blake3::hash(&bytes));
        self.parse(path, &bytes)
    }

    pub(crate) fn from_snapshot(root: &Path, bytes: &[u8]) -> Self {
        let path = root.join("compile_commands.json");
        let mut database = Self::default();
        if let Err(error) = database.parse(&path, bytes) {
            database
                .diagnostics
                .push(format!("{}: {error:#}", path.display()));
        }
        database
    }

    fn parse(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        let entries: Vec<serde_json::Value> = serde_json::from_slice(bytes)
            .context("expected a JSON array of compilation entries")?;
        let root = std::path::absolute(path.parent().context("missing database directory")?)?;
        for (index, value) in entries.into_iter().enumerate() {
            match Entry::parse(&root, value) {
                Ok((file, configuration)) => {
                    self.entries.entry(file).or_default().push(configuration)
                }
                Err(error) => self.diagnostics.push(format!(
                    "{} entry {}: {error:#}",
                    path.display(),
                    index + 1
                )),
            }
        }
        Ok(())
    }
}

impl Entry {
    fn parse(root: &Path, value: serde_json::Value) -> Result<(PathBuf, Configuration)> {
        let entry: Self = serde_json::from_value(value)?;
        if entry.directory.is_empty() || entry.file.is_empty() {
            bail!("expected nonempty directory and file");
        }
        if entry.directory.contains('\0') || entry.file.contains('\0') {
            bail!("embedded NUL in path");
        }
        let directory = normalize_path(&root.join(entry.directory));
        let file = normalize_path(&directory.join(entry.file));
        let arguments = match entry.arguments {
            Some(arguments) => arguments,
            None => tokenize(&entry.command.context("expected arguments or command")?)?,
        };
        if arguments.first().is_none_or(String::is_empty) {
            bail!("missing compiler executable");
        }
        if arguments.iter().any(|arg| arg.contains('\0')) {
            bail!("embedded NUL in argument");
        }
        let mut configuration = Configuration {
            directory,
            language: None,
            includes: Vec::new(),
            macros: Vec::new(),
        };
        configuration.parse_flags(&arguments[1..])?;
        Ok((file, configuration))
    }
}

impl Configuration {
    pub(crate) fn is_cpp(&self) -> Option<bool> {
        self.language.map(|language| language == Language::Cpp)
    }

    /// Resolve only against the eligible file inventory. The same include in a
    /// shared header can resolve differently under each translation unit.
    pub fn resolve_include(
        &self,
        from: &Path,
        name: &str,
        quoted: bool,
        files: &HashSet<PathBuf>,
    ) -> Option<PathBuf> {
        let local = from.parent().filter(|_| quoted);
        let directories = [
            IncludeKind::Quote,
            IncludeKind::User,
            IncludeKind::System,
            IncludeKind::After,
        ]
        .into_iter()
        .filter(|kind| quoted || *kind != IncludeKind::Quote)
        .flat_map(|kind| {
            self.includes
                .iter()
                .filter(move |(category, _)| *category == kind)
                .map(|(_, directory)| directory.as_path())
        });
        local
            .into_iter()
            .chain(directories)
            .map(|directory| normalize_path(&directory.join(name)))
            .find(|candidate| files.contains(candidate))
    }

    fn parse_flags(&mut self, arguments: &[String]) -> Result<()> {
        let mut args = arguments.iter();
        let mut standard = None;
        while let Some(argument) = args.next() {
            if argument == "--" {
                break;
            }
            if argument.starts_with('@') {
                bail!("response files are unsupported, expand {argument} in the database");
            }
            if let Some(value) = argument.strip_prefix("-std=") {
                standard = match value {
                    value if value.starts_with("c++") || value.starts_with("gnu++") => {
                        Some(Language::Cpp)
                    }
                    value
                        if value.starts_with("c")
                            || value.starts_with("gnu")
                            || value.starts_with("iso9899:") =>
                    {
                        Some(Language::C)
                    }
                    _ => None,
                };
                continue;
            }
            let Some(flag) = ["-iquote", "-isystem", "-idirafter", "-I", "-D", "-U", "-x"]
                .into_iter()
                .find(|flag| argument.starts_with(flag))
            else {
                continue;
            };
            let mut value = &argument[flag.len()..];
            if value.is_empty() {
                value = args
                    .next()
                    .filter(|next| !next.is_empty() && !next.starts_with('-'))
                    .with_context(|| format!("missing value for {flag}"))?;
            }
            match flag {
                "-D" => self.macros.push(Macro::Define(value.to_owned())),
                "-U" => self.macros.push(Macro::Undefine(value.to_owned())),
                "-x" => {
                    self.language = match value {
                        "c" | "c-header" | "cpp-output" => Some(Language::C),
                        "c++" | "c++-header" | "c++-cpp-output" => Some(Language::Cpp),
                        "none" => None,
                        _ => bail!("unsupported language for -x: {value}"),
                    }
                }
                _ => {
                    let kind = match flag {
                        "-iquote" => IncludeKind::Quote,
                        "-isystem" => IncludeKind::System,
                        "-idirafter" => IncludeKind::After,
                        _ => IncludeKind::User,
                    };
                    if value.starts_with('=') || value.starts_with("$SYSROOT") || value == "-" {
                        bail!("unsupported include path for {flag}: {value}");
                    }
                    self.includes
                        .push((kind, normalize_path(&self.directory.join(value))));
                }
            }
        }
        if self.language.is_none() {
            self.language = standard;
        }
        Ok(())
    }
}

fn tokenize(command: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
        } else if quote == Some('\'') {
            word.push(ch);
        } else if ch == '\\' {
            let next = chars.next().context("trailing escape in command")?;
            if quote.is_some() && !matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                word.push(ch);
            }
            if next == '\n' {
                continue;
            }
            word.push(next);
        } else if quote.is_some() {
            word.push(ch);
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch.is_ascii_whitespace() {
            if started {
                args.push(std::mem::take(&mut word));
                started = false;
            }
            continue;
        } else if matches!(ch, ';' | '&' | '|' | '<' | '>' | '`') {
            bail!("unsupported shell operator in command, use arguments instead");
        } else {
            word.push(ch);
        }
        started = true;
    }
    if quote.is_some() {
        bail!("unterminated quote in command");
    }
    if started {
        args.push(word);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_alternatives_and_resolves_paths_per_directory() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let entries = json!([
            {
                "directory": "build/a",
                "file": "../../src/main.c",
                "arguments": ["cc", "-xc", "-I", "../include space", "-DNAME=a b", "-U", "NAME"],
                "command": "ignored"
            },
            {
                "directory": root.join("build/b"),
                "file": root.join("src/main.c"),
                "command": r#"c++ -x c++ -iquote'quoted dir' -isystem "system dir" -idirafter ../last -DMSG=\"a\ b\" -I../inc\ dir"#
            }
        ]);
        std::fs::write(root.join("compile_commands.json"), entries.to_string()).unwrap();
        let database = Database::load(root);
        assert!(
            database.diagnostics.is_empty(),
            "{:?}",
            database.diagnostics
        );
        let alternatives = &database.entries[&root.join("src/main.c")];
        assert_eq!(alternatives.len(), 2);
        assert_eq!(alternatives[0].language, Some(Language::C));
        assert_eq!(
            alternatives[0].includes,
            [(IncludeKind::User, root.join("build/include space"))]
        );
        assert_eq!(
            alternatives[0].macros,
            [
                Macro::Define("NAME=a b".into()),
                Macro::Undefine("NAME".into())
            ]
        );
        assert_eq!(alternatives[1].language, Some(Language::Cpp));
        assert_eq!(
            alternatives[1].includes,
            [
                (IncludeKind::Quote, root.join("build/b/quoted dir")),
                (IncludeKind::System, root.join("build/b/system dir")),
                (IncludeKind::After, root.join("build/last")),
                (IncludeKind::User, root.join("build/inc dir")),
            ]
        );
        assert_eq!(
            alternatives[1].macros,
            [Macro::Define(r#"MSG="a b""#.into())]
        );
    }

    #[test]
    fn include_search_uses_category_order_and_quoted_local_precedence() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let (_, configuration) = Entry::parse(root, json!({
            "directory": "build",
            "file": "../main.cpp",
            "command": "cc -idirafter ../last -isystem ../system -I../first -I../second -iquote ../quote"
        })).unwrap();
        let source = root.join("src/shared.h");
        let mut files: HashSet<_> = ["src", "quote", "first", "second", "system", "last"]
            .into_iter()
            .map(|dir| root.join(dir).join("pick.h"))
            .collect();
        for dir in ["src", "quote", "first", "second", "system", "last"] {
            let path = root.join(dir).join("pick.h");
            assert_eq!(
                configuration.resolve_include(&source, "pick.h", true, &files),
                Some(path.clone())
            );
            assert_eq!(
                configuration.resolve_include(&source, "pick.h", false, &files),
                Some(if matches!(dir, "src" | "quote") {
                    root.join("first/pick.h")
                } else {
                    path.clone()
                })
            );
            files.remove(&path);
        }
        assert_eq!(
            configuration.resolve_include(&source, "pick.h", true, &files),
            None
        );
    }

    #[test]
    fn explicit_language_overrides_standard_hint() {
        let root = tempfile::tempdir().unwrap();
        let entry = |command: &str| {
            Entry::parse(
                root.path(),
                json!({"directory": ".", "file": "a.h", "command": command}),
            )
            .unwrap()
            .1
            .language
        };
        assert_eq!(entry("cc -std=gnu++20"), Some(Language::Cpp));
        assert_eq!(entry("cc -std=c17"), Some(Language::C));
        assert_eq!(entry("cc -xc++ -std=c17"), Some(Language::Cpp));
        assert_eq!(entry("cc -xc++ -x none"), None);
    }

    #[test]
    fn missing_invalid_and_changed_databases() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let path = root.join("compile_commands.json");
        let missing = Database::load(root);
        assert!(missing.fingerprint.is_none());
        assert!(missing.diagnostics.is_empty());
        std::fs::write(&path, "{").unwrap();
        let invalid = Database::load(root);
        assert!(invalid.diagnostics[0].contains("JSON array"));
        std::fs::write(&path, "[]").unwrap();
        let empty = Database::load(root);
        assert!(empty.diagnostics.is_empty());
        assert_ne!(empty.fingerprint, invalid.fingerprint);
        assert_ne!(empty.fingerprint, missing.fingerprint);
    }

    #[test]
    fn bad_entries_do_not_discard_valid_neighbors() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let entries = json!([
            {"directory": ".", "file": "a.c"},
            {"directory": ".", "file": "a.c", "command": "cc -I'broken"},
            {"directory": ".", "file": "a.c", "arguments": ["cc", "-D"]},
            {"directory": ".", "file": "a.c", "command": "cc @flags"},
            {"directory": ".", "file": "a.c", "command": "cc -x rust"},
            {"directory": ".", "file": "a.c", "command": "cc a.c && touch marker"},
            {"directory": ".", "file": "a.c", "arguments": ["cc", "-Iinc", "a.c"]}
        ]);
        std::fs::write(root.join("compile_commands.json"), entries.to_string()).unwrap();
        let database = Database::load(root);
        assert_eq!(database.entries[&root.join("a.c")].len(), 1);
        assert_eq!(database.diagnostics.len(), 6);
        for (index, error) in database.diagnostics.iter().enumerate() {
            assert!(error.contains(&format!("entry {}", index + 1)));
        }
        assert!(!root.join("marker").exists());
    }
}
