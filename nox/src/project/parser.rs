use crate::core::error::{Error, Result};
use crate::core::model::{Project, Setting, Target, TargetKind, TargetLanguage};
use crate::core::output;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
enum Token {
    Word(String),
    String(String),
    Command(String),
    Symbol(char),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    String(String),
    Bool(bool),
    List(Vec<Value>),
    Reference(String),
}

pub fn parse_file(path: &Path) -> Result<Project> {
    Ok(parse_file_projects(path)?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Config("nox.build must define at least one project".to_string()))?)
}

pub fn parse_file_projects(path: &Path) -> Result<Vec<Project>> {
    let text = fs::read_to_string(path)?;
    parse_projects(&text, path.parent().unwrap_or(Path::new(".")))
}

pub fn parse(text: &str, root: &Path) -> Result<Project> {
    Ok(parse_projects(text, root)?
        .into_iter()
        .next()
        .ok_or_else(|| Error::Config("nox.build must define at least one project".to_string()))?)
}

pub fn parse_projects(text: &str, root: &Path) -> Result<Vec<Project>> {
    let tokens = lex(text)?;
    let mut parser = Parser {
        tokens,
        position: 0,
        root,
        bindings: HashMap::new(),
        settings: HashMap::new(),
    };
    parser.projects()
}

fn lex(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_whitespace() {
            continue;
        }
        if character == '#' {
            while chars.next().is_some_and(|value| value != '\n') {}
            continue;
        }
        if character == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    while chars.next().is_some_and(|value| value != '\n') {}
                    continue;
                }
                Some('*') => {
                    chars.next();
                    let mut closed = false;
                    while let Some(value) = chars.next() {
                        if value == '*' && chars.next_if_eq(&'/').is_some() {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err(Error::Parse("unterminated block comment".to_string()));
                    }
                    continue;
                }
                _ => {}
            }
        }
        if "{}[]=(),:.".contains(character) {
            tokens.push(Token::Symbol(character));
            continue;
        }
        if character == '"' {
            let mut value = String::new();
            let mut closed = false;
            while let Some(next) = chars.next() {
                if next == '"' {
                    closed = true;
                    break;
                }
                if next == '\\' {
                    value.push(
                        chars
                            .next()
                            .ok_or_else(|| Error::Parse("unterminated string".to_string()))?,
                    );
                } else {
                    value.push(next);
                }
            }
            if !closed {
                return Err(Error::Parse("unterminated string".to_string()));
            }
            tokens.push(Token::String(value));
            continue;
        }
        if character == '`' {
            let mut value = String::new();
            let mut closed = false;
            while let Some(next) = chars.next() {
                if next == '`' {
                    closed = true;
                    break;
                }
                value.push(next);
            }
            if !closed {
                return Err(Error::Parse(
                    "unterminated command substitution".to_string(),
                ));
            }
            tokens.push(Token::Command(value));
            continue;
        }
        let mut value = String::from(character);
        while let Some(next) = chars.peek().copied() {
            if next.is_whitespace() || "{}[]=(),.:\"`".contains(next) {
                break;
            }
            value.push(next);
            chars.next();
        }
        tokens.push(Token::Word(value));
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: Vec<Token>,
    position: usize,
    root: &'a Path,
    bindings: HashMap<String, Value>,
    settings: HashMap<String, Setting>,
}

impl<'a> Parser<'a> {
    fn projects(&mut self) -> Result<Vec<Project>> {
        loop {
            if self.take_word("set") || self.is_setting_start() {
                self.setting()?;
            } else {
                break;
            }
        }
        let mut projects = Vec::new();
        while self.position < self.tokens.len() {
            self.expect_word("project")?;
            projects.push(self.project_body()?);
        }
        if projects.is_empty() {
            return Err(Error::Config(
                "nox.build must define at least one project".to_string(),
            ));
        }
        Ok(projects)
    }

    fn project_body(&mut self) -> Result<Project> {
        let name = self.string_or_word()?;
        self.expect_symbol('{')?;
        let mut version = None;
        let mut version_files = None;
        let mut description = String::new();
        let mut license = String::new();
        let mut edition = "1".to_string();
        let mut dependencies = Vec::new();
        let mut repository = None;
        let mut website = None;
        let mut authors = Vec::new();
        let mut maintainers = Vec::new();
        let mut targets = Vec::new();
        let mut extra_env = HashMap::new();
        while !self.take_symbol('}') {
            match self.word()?.as_str() {
                "let" => self.binding()?,
                "extra" => {
                    self.expect_symbol('.')?;
                    match self.word()?.as_str() {
                        "env" => {
                            extra_env.extend(self.environment_block()?);
                        }
                        unknown => {
                            return Err(Error::Parse(format!(
                                "unknown project member 'extra.{unknown}'"
                            )));
                        }
                    }
                }
                "version" => {
                    self.expect_symbol('=')?;
                    version = Some(self.string_or_file("version")?);
                }
                "version_files" => {
                    self.expect_symbol('=')?;
                    version_files = Some(
                        self.paths()?
                            .into_iter()
                            .map(std::path::PathBuf::from)
                            .collect(),
                    );
                }
                "description" => {
                    self.expect_symbol('=')?;
                    description = self.string_or_word()?;
                }
                "license" => {
                    self.expect_symbol('=')?;
                    license = self.string_or_file("license")?;
                }
                "edition" => {
                    self.expect_symbol('=')?;
                    edition = self.string_or_word()?;
                }
                "dependencies" => {
                    self.expect_symbol('=')?;
                    dependencies = self.strings()?;
                }
                "repository" => {
                    self.expect_symbol('=')?;
                    repository = Some(self.string_or_word()?);
                }
                "website" => {
                    self.expect_symbol('=')?;
                    website = Some(self.string_or_word()?);
                }
                "authors" => {
                    self.expect_symbol('=')?;
                    authors = self.strings()?;
                }
                "maintainers" => {
                    self.expect_symbol('=')?;
                    maintainers = self.strings()?;
                }
                "executable" => {
                    let language = if self.take_symbol('.') {
                        let value = self.word()?;
                        Some(TargetLanguage::parse(&value).ok_or_else(|| {
                            Error::Config(format!("unsupported executable language '{value}'"))
                        })?)
                    } else {
                        None
                    };
                    targets.push(self.target(TargetKind::Executable { language })?)
                }
                "library" => {
                    let kind = if self.take_symbol('.') {
                        self.word()?
                    } else {
                        return Err(Error::Config(
                            "library targets require a kind such as library.static or library.rust"
                                .to_string(),
                        ));
                    };
                    let target_kind = match kind.as_str() {
                        "qsharp" => TargetKind::QSharpLibrary,
                        "rust" => TargetKind::RustLibrary,
                        "static" => TargetKind::StaticLibrary,
                        "shared" => TargetKind::SharedLibrary,
                        _ => {
                            return Err(Error::Config(format!("unsupported library kind '{kind}'")));
                        }
                    };
                    targets.push(self.target(target_kind)?)
                }
                "qsharp_library" => {
                    output::warning(
                        "'qsharp_library' is deprecated; use 'library.qsharp' instead. It will be removed in v1.5.0.",
                    );
                    targets.push(self.target(TargetKind::QSharpLibrary)?)
                }
                "static_library" | "static" => {
                    output::warning(
                        "'static_library' and 'static' are deprecated; use 'library.static' instead. They will be removed in v1.5.0.",
                    );
                    targets.push(self.target(TargetKind::StaticLibrary)?)
                }
                "shared_library" | "shared" => {
                    output::warning(
                        "'shared_library' and 'shared' are deprecated; use 'library.shared' instead. They will be removed in v1.5.0.",
                    );
                    targets.push(self.target(TargetKind::SharedLibrary)?)
                }
                "rust_library" => {
                    output::warning(
                        "'rust_library' is deprecated; use 'library.rust' instead. It will be removed in v1.5.0.",
                    );
                    targets.push(self.target(TargetKind::RustLibrary)?)
                }
                unknown => return Err(Error::Parse(format!("unknown project member '{unknown}'"))),
            }
        }
        if targets.is_empty() {
            return Err(Error::Config(
                "project must define at least one target".to_string(),
            ));
        }
        Ok(Project {
            name,
            version,
            version_files,
            description,
            license,
            edition,
            dependencies,
            repository,
            website,
            authors,
            maintainers,
            targets,
            settings: self.settings.clone(),
            extra_env,
        })
    }

    fn environment_block(&mut self) -> Result<HashMap<String, String>> {
        self.expect_symbol('{')?;
        let mut values = HashMap::new();
        while !self.take_symbol('}') {
            let name = self.string_or_word()?;
            self.expect_symbol('=')?;
            let value = self.string_or_word()?;
            values.insert(name, value);
        }
        Ok(values)
    }

    fn setting(&mut self) -> Result<()> {
        let name = self.word()?;
        self.expect_symbol(':')?;
        self.expect_symbol('=')?;
        let value = self.value()?;
        let setting = match self.resolve(&value)? {
            Value::String(value) => Setting::String(value),
            Value::List(values) => Setting::List(
                values
                    .into_iter()
                    .map(|value| match value {
                        Value::String(value) => Ok(value),
                        _ => Err(Error::Config(format!(
                            "setting '{name}' must contain only strings"
                        ))),
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
            Value::Bool(_) | Value::Reference(_) => {
                return Err(Error::Config(format!(
                    "setting '{name}' must be a string or list"
                )));
            }
        };
        self.settings.insert(name, setting);
        Ok(())
    }

    fn is_setting_start(&self) -> bool {
        matches!(self.tokens.get(self.position), Some(Token::Word(_)))
            && matches!(self.tokens.get(self.position + 1), Some(Token::Symbol(':')))
    }

    fn target(&mut self, kind: TargetKind) -> Result<Target> {
        let name = self.string_or_word()?;
        self.expect_symbol('{')?;
        let mut target = Target {
            name,
            kind,
            sources: Vec::new(),
            dependencies: Vec::new(),
            include_dirs: Vec::new(),
            defines: Vec::new(),
            flags: Vec::new(),
            linker_flags: Vec::new(),
            gradle_tasks: Vec::new(),
            gradle_options: Vec::new(),
            gradle_run_tasks: Vec::new(),
            gradle_run_options: Vec::new(),
            install: false,
        };
        while !self.take_symbol('}') {
            let field = self.word()?;
            self.expect_symbol('=')?;
            match field.as_str() {
                "sources" => target.sources = self.paths()?,
                "dependencies" | "depends" => target.dependencies = self.strings()?,
                "include_dirs" | "includes" => target.include_dirs = self.paths()?,
                "defines" => target.defines = self.strings()?,
                "flags" => target.flags = self.strings()?,
                "linker_flags" => target.linker_flags = self.strings()?,
                "gradle_tasks" | "tasks" => target.gradle_tasks = self.strings()?,
                "gradle_options" | "options" => target.gradle_options = self.strings()?,
                "gradle_run_tasks" | "run_tasks" => target.gradle_run_tasks = self.strings()?,
                "gradle_run_options" | "run_options" => {
                    target.gradle_run_options = self.strings()?
                }
                "install" => target.install = self.boolean()?,
                unknown => {
                    return Err(Error::Parse(format!("unknown target property '{unknown}'")));
                }
            }
        }
        if target.sources.is_empty()
            && !matches!(
                target.kind,
                TargetKind::Executable {
                    language: Some(TargetLanguage::Gradle)
                }
            )
        {
            return Err(Error::Config(format!(
                "target '{}' has no sources",
                target.name
            )));
        }
        Ok(target)
    }

    fn paths(&mut self) -> Result<Vec<PathBuf>> {
        let values = self.strings_or_glob()?;
        Ok(values
            .into_iter()
            .map(|value| self.root.join(value))
            .collect())
    }

    fn strings_or_glob(&mut self) -> Result<Vec<String>> {
        if self.take_word("glob") {
            self.expect_symbol('(')?;
            let pattern = self.string_or_word()?;
            self.expect_symbol(')')?;
            return expand_glob(self.root, &pattern);
        }
        self.strings()
    }

    fn strings(&mut self) -> Result<Vec<String>> {
        if let Some(Token::Word(name)) = self.tokens.get(self.position) {
            if self.bindings.contains_key(name) {
                self.position += 1;
                return self.value_as_strings(name);
            }
        }
        self.expect_symbol('[')?;
        let mut values = Vec::new();
        while !self.take_symbol(']') {
            values.push(self.string_or_word()?);
            let _ = self.take_symbol(',');
        }
        Ok(values)
    }

    fn boolean(&mut self) -> Result<bool> {
        let value = self.word()?;
        if self.bindings.contains_key(&value) {
            return self.value_as_bool(&value);
        }
        match value.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            value => Err(Error::Parse(format!("expected boolean, got '{value}'"))),
        }
    }

    fn string_or_word(&mut self) -> Result<String> {
        match self.next() {
            Some(Token::String(value)) => Ok(value),
            Some(Token::Word(value)) => {
                if self.bindings.contains_key(&value) {
                    self.value_as_string(&value)
                } else {
                    Ok(value)
                }
            }
            _ => Err(Error::Parse("expected a string or identifier".to_string())),
        }
    }

    fn binding(&mut self) -> Result<()> {
        let name = self.word()?;
        if self.bindings.contains_key(&name) {
            return Err(Error::Config(format!(
                "binding '{name}' is declared more than once"
            )));
        }
        self.expect_symbol('=')?;
        let value = self.value()?;
        self.bindings.insert(name, value);
        Ok(())
    }

    fn value(&mut self) -> Result<Value> {
        match self.next() {
            Some(Token::String(value)) => Ok(Value::String(value)),
            Some(Token::Command(command)) => run_command_substitution(&command),
            Some(Token::Word(value)) => {
                if value == "true" {
                    Ok(Value::Bool(true))
                } else if value == "false" {
                    Ok(Value::Bool(false))
                } else if self.bindings.contains_key(&value) {
                    Ok(Value::Reference(value))
                } else {
                    Ok(Value::String(value))
                }
            }
            Some(Token::Symbol('[')) => {
                let mut values = Vec::new();
                while !self.take_symbol(']') {
                    values.push(self.value()?);
                    let _ = self.take_symbol(',');
                }
                Ok(Value::List(values))
            }
            _ => Err(Error::Parse("expected a binding value".to_string())),
        }
    }

    fn resolve(&self, value: &Value) -> Result<Value> {
        match value {
            Value::Reference(name) => self
                .bindings
                .get(name)
                .ok_or_else(|| Error::Config(format!("binding '{name}' is not defined")))
                .and_then(|value| self.resolve(value)),
            Value::List(values) => Ok(Value::List(
                values
                    .iter()
                    .map(|value| self.resolve(value))
                    .collect::<Result<Vec<_>>>()?,
            )),
            value => Ok(value.clone()),
        }
    }

    fn value_as_string(&self, name: &str) -> Result<String> {
        match self.resolve(
            self.bindings
                .get(name)
                .ok_or_else(|| Error::Config(format!("binding '{name}' is not defined")))?,
        )? {
            Value::String(value) => Ok(value),
            _ => Err(Error::Config(format!("binding '{name}' must be a string"))),
        }
    }

    fn value_as_bool(&self, name: &str) -> Result<bool> {
        match self.resolve(
            self.bindings
                .get(name)
                .ok_or_else(|| Error::Config(format!("binding '{name}' is not defined")))?,
        )? {
            Value::Bool(value) => Ok(value),
            _ => Err(Error::Config(format!("binding '{name}' must be a boolean"))),
        }
    }

    fn value_as_strings(&self, name: &str) -> Result<Vec<String>> {
        match self.resolve(
            self.bindings
                .get(name)
                .ok_or_else(|| Error::Config(format!("binding '{name}' is not defined")))?,
        )? {
            Value::List(values) => values
                .into_iter()
                .map(|value| match value {
                    Value::String(value) => Ok(value),
                    _ => Err(Error::Config(format!(
                        "binding '{name}' must contain only strings"
                    ))),
                })
                .collect(),
            _ => Err(Error::Config(format!("binding '{name}' must be a list"))),
        }
    }

    fn string_or_file(&mut self, field: &str) -> Result<String> {
        if self.take_word("file") {
            self.expect_symbol('(')?;
            let relative = self.string_or_word()?;
            self.expect_symbol(')')?;
            let path = self.root.join(&relative);
            let value = fs::read_to_string(&path).map_err(|error| {
                Error::Config(format!(
                    "could not read {field} file '{}': {error}",
                    path.display()
                ))
            })?;
            let value = value.trim();
            if value.is_empty() {
                return Err(Error::Config(format!(
                    "{field} file '{}' is empty",
                    path.display()
                )));
            }
            if field == "license" {
                return crate::project::license::identify_file(&path).map_err(Error::Config);
            }
            return Ok(value.to_string());
        }
        self.string_or_word()
    }

    fn word(&mut self) -> Result<String> {
        match self.next() {
            Some(Token::Word(value)) => Ok(value),
            _ => Err(Error::Parse("expected an identifier".to_string())),
        }
    }

    fn expect_word(&mut self, expected: &str) -> Result<()> {
        let actual = self.word()?;
        if actual == expected {
            Ok(())
        } else {
            Err(Error::Parse(format!(
                "expected '{expected}', got '{actual}'"
            )))
        }
    }
    fn take_word(&mut self, expected: &str) -> bool {
        matches!(self.tokens.get(self.position), Some(Token::Word(value)) if value == expected) && {
            self.position += 1;
            true
        }
    }
    fn expect_symbol(&mut self, expected: char) -> Result<()> {
        if self.take_symbol(expected) {
            Ok(())
        } else {
            Err(Error::Parse(format!("expected '{expected}'")))
        }
    }
    fn take_symbol(&mut self, expected: char) -> bool {
        matches!(self.tokens.get(self.position), Some(Token::Symbol(value)) if *value == expected)
            && {
                self.position += 1;
                true
            }
    }
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        self.position += usize::from(token.is_some());
        token
    }
}

fn run_command_substitution(command: &str) -> Result<Value> {
    let output = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", command])
            .output()?
    } else {
        std::process::Command::new("sh")
            .args(["-c", command])
            .output()?
    };
    if !output.status.success() {
        return Err(Error::Process(format!(
            "command substitution '{command}' exited with {}",
            output.status
        )));
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        return Err(Error::Config(format!(
            "command substitution '{command}' produced no output"
        )));
    }
    Ok(Value::String(value))
}

fn expand_glob(root: &Path, pattern: &str) -> Result<Vec<String>> {
    let (directory, prefix, suffix) = pattern
        .split_once('*')
        .map(|(left, right)| (Path::new(left), left, right))
        .ok_or_else(|| Error::Parse("glob requires a '*' pattern".to_string()))?;
    let absolute = root.join(directory);
    let mut results = Vec::new();
    for entry in fs::read_dir(&absolute)? {
        let path = entry?.path();
        if path.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with(prefix.rsplit('/').next().unwrap_or(prefix))
                        && name.ends_with(suffix)
                })
        {
            results.push(
                path.strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    results.sort();
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::parse;
    use crate::core::model::{TargetKind, TargetLanguage};
    use std::path::Path;

    #[test]
    fn parses_atom_executable_target() {
        let project = parse(
            r#"
                project "atom-app" {
                    executable.atom "app" {
                        sources = ["main.atom"]
                    }
                }
            "#,
            Path::new("."),
        )
        .unwrap();
        let target = project.target("app").unwrap();
        assert_eq!(target.sources.len(), 1);
        assert!(matches!(
            &target.kind,
            TargetKind::Executable {
                language: Some(TargetLanguage::Atom)
            }
        ));
    }
}
