use crate::build_system::state::BuildState;
use crate::core::error::{Error, Result};
use crate::core::model::{Project, Target, TargetKind, TargetLanguage};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;

pub fn build(project: &Project, state: &BuildState, jobs: usize) -> Result<()> {
    let order = crate::core::graph::order(project)?;
    let jobs = jobs.max(1);
    for name in order {
        let target = project
            .target(&name)
            .ok_or_else(|| Error::Config(format!("missing target '{name}'")))?;
        build_one_target(project, target, state, jobs)?;
    }
    Ok(())
}

pub fn build_selected(
    project: &Project,
    target_name: &str,
    state: &BuildState,
    jobs: usize,
) -> Result<()> {
    for name in selected_build_order(project, target_name)? {
        let target = project
            .target(&name)
            .ok_or_else(|| Error::Config(format!("missing target '{name}'")))?;
        build_one_target(project, target, state, jobs)?;
    }
    Ok(())
}

fn selected_build_order(project: &Project, target_name: &str) -> Result<Vec<String>> {
    let order = crate::core::graph::order(project)?;
    let mut required = HashSet::new();
    collect_dependencies(project, target_name, &mut required)?;
    Ok(order
        .into_iter()
        .filter(|name| required.contains(name))
        .collect())
}

fn collect_dependencies(
    project: &Project,
    name: &str,
    required: &mut HashSet<String>,
) -> Result<()> {
    if !required.insert(name.to_string()) {
        return Ok(());
    }
    let target = project
        .target(name)
        .ok_or_else(|| Error::Config(format!("missing target '{name}'")))?;
    for dependency in &target.dependencies {
        collect_dependencies(project, dependency, required)?;
    }
    Ok(())
}

fn build_one_target(
    project: &Project,
    target: &Target,
    state: &BuildState,
    jobs: usize,
) -> Result<()> {
    let output_dir = state
        .build_dir
        .join(&state.configuration)
        .join(&target.name);
    fs::create_dir_all(&output_dir)?;
    if matches!(
        &target.kind,
        TargetKind::Executable {
            language: Some(TargetLanguage::Gradle)
        }
    ) {
        let mut arguments = if target.gradle_tasks.is_empty() {
            vec![target.name.clone()]
        } else {
            target.gradle_tasks.clone()
        };
        arguments.extend(target.gradle_options.clone());
        crate::build_system::gradle::run(&state.root, &arguments)?;
        crate::core::output::action("ran Gradle", target.name.as_str());
        return Ok(());
    }
    let special_language = match target.kind {
        TargetKind::Executable {
            language: Some(TargetLanguage::Rust),
        }
        | TargetKind::RustLibrary => Some(crate::toolchain::rider::RiderKind::Rust),
        TargetKind::Executable {
            language: Some(TargetLanguage::D),
        } => Some(crate::toolchain::rider::RiderKind::D),
        _ => None,
    };
    if let Some(language) = special_language {
        let compiler = if language == crate::toolchain::rider::RiderKind::D {
            crate::toolchain::detection::detect_rider(crate::toolchain::rider::RiderKind::D)?
        } else {
            crate::toolchain::detection::detect_rust()?
        };
        let source = target
            .sources
            .first()
            .ok_or_else(|| Error::Config("Rust target has no source".to_string()))?;
        let output = artifact_path(&output_dir, target);
        if language == crate::toolchain::rider::RiderKind::Rust
            && state.root.join("Cargo.toml").is_file()
        {
            build_cargo_target(target, state, &output)?;
            crate::core::output::action("built", output.display());
            return Ok(());
        }
        let mut command = Command::new(compiler);
        if language == crate::toolchain::rider::RiderKind::D {
            command.arg("-J").arg(&state.root);
        }
        if language == crate::toolchain::rider::RiderKind::D {
            command.args(&target.sources);
        } else {
            command.arg(source);
        }
        if language == crate::toolchain::rider::RiderKind::D {
            command.arg("-of").arg(&output);
        } else {
            command.arg("-o").arg(&output);
        }
        command.args(&target.flags);
        command.args(&state.compile_flags);
        if target.kind == TargetKind::RustLibrary {
            command.args(["--crate-type", "lib"]);
        }
        if language == crate::toolchain::rider::RiderKind::D {
            command.args(target.linker_flags.iter().map(|flag| {
                flag.strip_prefix("-l")
                    .map(|library| format!("-L-l{library}"))
                    .unwrap_or_else(|| flag.clone())
            }));
        }
        run(command)?;
        crate::core::output::action("built", output.display());
        return Ok(());
    }
    let rider = rider_for_target(target).or_else(|| {
        target.sources.first().and_then(|source| {
            crate::toolchain::rider::for_source(source.as_path()).map(|rider| rider.kind)
        })
    });
    if let Some(rider) = rider {
        if !matches!(
            rider,
            crate::toolchain::rider::RiderKind::C | crate::toolchain::rider::RiderKind::Cpp
        ) {
            return build_external_target(target, state, &output_dir, rider);
        }
    }
    let sources = Arc::new(target.sources.clone());
    let next = Arc::new(std::sync::Mutex::new(0usize));
    let mut threads = Vec::new();
    for _ in 0..jobs.min(sources.len().max(1)) {
        let sources = Arc::clone(&sources);
        let next = Arc::clone(&next);
        let target = target.clone();
        let state = state.clone();
        let output_dir = output_dir.clone();
        threads.push(thread::spawn(move || -> Result<Vec<PathBuf>> {
            let mut outputs = Vec::new();
            loop {
                let index = {
                    let mut value = next
                        .lock()
                        .map_err(|_| Error::Process("worker lock poisoned".to_string()))?;
                    if *value >= sources.len() {
                        None
                    } else {
                        let result = *value;
                        *value += 1;
                        Some(result)
                    }
                };
                let Some(index) = index else { break };
                outputs.push(compile(&sources[index], &target, &state, &output_dir)?);
            }
            Ok(outputs)
        }));
    }
    let mut objects = Vec::new();
    for thread in threads {
        objects.extend(
            thread
                .join()
                .map_err(|_| Error::Process("build worker panicked".to_string()))??,
        );
    }
    let output = artifact_path(&output_dir, target);
    let mut args = target.linker_flags.clone();
    match target.kind {
        TargetKind::StaticLibrary => {
            let mut command = Command::new(&state.archiver);
            command.arg("-rcs").arg(&output).args(&objects);
            run(command)?;
        }
        TargetKind::SharedLibrary => {
            args.insert(0, "-shared".to_string());
            let linker = linker_for_target(target, &state.linker);
            let mut command = Command::new(linker);
            command.args(args).args(&objects).arg("-o").arg(&output);
            run(command)?;
        }
        TargetKind::Executable { .. } | TargetKind::QSharpLibrary => {
            let linker = linker_for_target(target, &state.linker);
            let mut command = Command::new(linker);
            command.args(args).args(&objects);
            for dependency in &target.dependencies {
                command.arg(
                    project
                        .target(dependency)
                        .map(|item| {
                            artifact_path(
                                &state.build_dir.join(&state.configuration).join(&item.name),
                                item,
                            )
                        })
                        .ok_or_else(|| {
                            Error::Config(format!("unknown dependency '{dependency}'"))
                        })?,
                );
            }
            command.arg("-o").arg(&output);
            run(command)?;
        }
        TargetKind::RustLibrary => {
            unreachable!()
        }
    }
    crate::core::output::action("built", output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::selected_build_order;
    use crate::core::model::{Project, Target, TargetKind};
    use std::collections::HashMap;

    fn target(name: &str, dependencies: &[&str]) -> Target {
        Target {
            name: name.to_string(),
            kind: TargetKind::Executable { language: None },
            sources: Vec::new(),
            dependencies: dependencies.iter().map(|name| name.to_string()).collect(),
            include_dirs: Vec::new(),
            defines: Vec::new(),
            flags: Vec::new(),
            linker_flags: Vec::new(),
            gradle_tasks: Vec::new(),
            gradle_options: Vec::new(),
            gradle_run_tasks: Vec::new(),
            gradle_run_options: Vec::new(),
            install: false,
        }
    }

    fn project() -> Project {
        Project {
            name: "demo".to_string(),
            version: None,
            version_files: None,
            description: String::new(),
            license: String::new(),
            edition: "1".to_string(),
            dependencies: Vec::new(),
            repository: None,
            website: None,
            authors: Vec::new(),
            maintainers: Vec::new(),
            targets: vec![
                target("core", &[]),
                target("support", &["core"]),
                target("app", &["support"]),
                target("worker", &[]),
            ],
            settings: HashMap::new(),
            extra_env: HashMap::new(),
        }
    }

    #[test]
    fn includes_only_requested_target_and_dependencies() {
        assert_eq!(
            selected_build_order(&project(), "app").unwrap(),
            ["core", "support", "app"]
        );
    }

    #[test]
    fn selected_independent_target_excludes_other_executables() {
        assert_eq!(
            selected_build_order(&project(), "worker").unwrap(),
            ["worker"]
        );
    }
}

fn build_cargo_target(target: &Target, state: &BuildState, output: &Path) -> Result<()> {
    let target_dir = state
        .build_dir
        .join(&state.configuration)
        .join(&target.name)
        .join("cargo-target");
    let mut command = Command::new("cargo");
    command
        .args(["build", "--manifest-path"])
        .arg(state.root.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir);
    if state.configuration == "release" {
        command.arg("--release");
    }
    run(command)?;
    let built = cargo_artifact_path(&target_dir, target, &state.configuration);
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(&built, output).map_err(|error| {
        Error::Process(format!(
            "Cargo built '{}' but the artifact could not be copied to '{}': {error}",
            built.display(),
            output.display()
        ))
    })?;
    Ok(())
}

fn cargo_artifact_path(target_dir: &Path, target: &Target, configuration: &str) -> PathBuf {
    let artifact_name = match target.kind {
        TargetKind::RustLibrary => format!("lib{}.rlib", target.name),
        TargetKind::Executable { .. } => {
            if cfg!(windows) {
                format!("{}.exe", target.name)
            } else {
                target.name.clone()
            }
        }
        _ => target.name.clone(),
    };
    target_dir.join(configuration).join(artifact_name)
}

fn build_external_target(
    target: &Target,
    state: &BuildState,
    output_dir: &Path,
    kind: crate::toolchain::rider::RiderKind,
) -> Result<()> {
    let tool = crate::toolchain::detection::detect_rider(kind)?;
    let output = external_artifact_path(output_dir, target, kind);
    fs::create_dir_all(output_dir)?;
    match kind {
        crate::toolchain::rider::RiderKind::Atom => {
            if !matches!(target.kind, TargetKind::Executable { .. }) {
                return Err(Error::Config(
                    "the Adam Rider does not yet support Atom library targets".to_string(),
                ));
            }
            if !target.flags.is_empty()
                || !target.linker_flags.is_empty()
                || !state.compile_flags.is_empty()
                || !target.dependencies.is_empty()
                || !target.include_dirs.is_empty()
                || !target.defines.is_empty()
            {
                return Err(Error::Config(
                    "the Adam Rider does not yet support extra flags, include paths, definitions, or target dependencies"
                        .to_string(),
                ));
            }
            let source = atom_entry_source(target)?;
            let mut command = Command::new(tool);
            command.arg("build").arg(source).arg("-o").arg(&output);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Go => {
            let mut command = Command::new(tool);
            command
                .arg("build")
                .arg("-o")
                .arg(&output)
                .args(&target.sources);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::D => {
            let mut command = Command::new(&tool);
            if tool.ends_with("gdc") {
                command.args(&target.sources).arg("-o").arg(&output);
            } else {
                command
                    .args(&target.sources)
                    .arg(format!("-of={}", output.display()));
            }
            command.args(&target.flags);
            command.args(&state.compile_flags);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Java => {
            let classes = output_dir.join("classes");
            fs::create_dir_all(&classes)?;
            let mut compile = Command::new(tool);
            compile.arg("-d").arg(&classes).args(&target.sources);
            run(compile)?;
            let mut archive = Command::new("jar");
            archive
                .args(["--create", "--file"])
                .arg(&output)
                .arg("-C")
                .arg(&classes)
                .arg(".");
            run(archive)?;
        }
        crate::toolchain::rider::RiderKind::CSharp => {
            let mut command = Command::new(tool);
            command
                .arg("-nologo")
                .arg(format!("-out:{}", output.display()))
                .args(&target.sources);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::QSharp => {
            let project_dir = output_dir.join("project");
            fs::create_dir_all(&project_dir)?;
            for source in &target.sources {
                let name = source.file_name().ok_or_else(|| {
                    Error::Config(format!("invalid Q# source path '{}'", source.display()))
                })?;
                fs::copy(source, project_dir.join(name))?;
            }
            let project_name = format!("{}.csproj", target.name);
            let project_file = project_dir.join(&project_name);
            let output_type = if matches!(target.kind, TargetKind::Executable { .. }) {
                "Exe"
            } else {
                "Library"
            };
            let project_xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<Project Sdk="Microsoft.Quantum.Sdk/0.27.253010">
  <PropertyGroup>
        <TargetFramework>net6.0</TargetFramework>
    <OutputType>{output_type}</OutputType>
  </PropertyGroup>
</Project>
"#
            );
            fs::write(&project_file, project_xml)?;
            let mut command = Command::new(tool);
            command
                .arg("build")
                .arg("-nologo")
                .arg("--verbosity")
                .arg("minimal")
                .arg("--output")
                .arg(output_dir)
                .arg(&project_file);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Swift => {
            let mut command = Command::new(tool);
            command.args(&target.sources);
            command.args(&target.flags);
            command.args(&state.compile_flags);
            command.arg("-o").arg(&output);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Zig => {
            let source = target
                .sources
                .first()
                .ok_or_else(|| Error::Config("Zig target has no source".to_string()))?;
            let mut command = Command::new(tool);
            command
                .arg("build-exe")
                .arg(source)
                .arg(format!("-femit-bin={}", output.display()));
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Python => {
            let source = target
                .sources
                .first()
                .ok_or_else(|| Error::Config("Python target has no source".to_string()))?;
            let mut check = Command::new(tool);
            check.args(["-m", "py_compile"]).arg(source);
            run(check)?;
            fs::copy(source, &output)?;
        }
        crate::toolchain::rider::RiderKind::JavaScript => {
            let source = target
                .sources
                .first()
                .ok_or_else(|| Error::Config("JavaScript target has no source".to_string()))?;
            let mut check = Command::new(tool);
            check.args(["--check"]).arg(source);
            run(check)?;
            fs::copy(source, &output)?;
        }
        crate::toolchain::rider::RiderKind::TypeScript => {
            let source = target
                .sources
                .first()
                .ok_or_else(|| Error::Config("TypeScript target has no source".to_string()))?;
            let generated = output_dir.join("generated");
            fs::create_dir_all(&generated)?;
            let mut command = Command::new(tool);
            command
                .args([
                    source.to_string_lossy().as_ref(),
                    "--target",
                    "ES2020",
                    "--module",
                    "commonjs",
                    "--outDir",
                ])
                .arg(&generated);
            run(command)?;
            let javascript = generated
                .join(
                    source
                        .file_stem()
                        .and_then(|value| value.to_str())
                        .unwrap_or("main"),
                )
                .with_extension("js");
            fs::copy(javascript, &output)?;
        }
        crate::toolchain::rider::RiderKind::Kotlin => {
            let mut command = Command::new(tool);
            command
                .args(&target.sources)
                .args(["-include-runtime", "-d"])
                .arg(&output);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::Haskell => {
            let mut command = Command::new(tool);
            command
                .args(["-outputdir"])
                .arg(output_dir)
                .args(&target.sources)
                .args(["-o"])
                .arg(&output)
                .args(&target.flags)
                .args(&state.compile_flags);
            run(command)?;
        }
        crate::toolchain::rider::RiderKind::C
        | crate::toolchain::rider::RiderKind::Cpp
        | crate::toolchain::rider::RiderKind::Rust => {
            unreachable!()
        }
        crate::toolchain::rider::RiderKind::Ruby
        | crate::toolchain::rider::RiderKind::FSharp
        | crate::toolchain::rider::RiderKind::Lua
        | crate::toolchain::rider::RiderKind::Php => {
            return Err(Error::Config(format!(
                "{} scripts can be run directly, but are not supported as build targets yet",
                match kind {
                    crate::toolchain::rider::RiderKind::Ruby => "Ruby",
                    crate::toolchain::rider::RiderKind::FSharp => "F#",
                    crate::toolchain::rider::RiderKind::Lua => "Lua",
                    crate::toolchain::rider::RiderKind::Php => "PHP",
                    _ => unreachable!(),
                }
            )));
        }
    }
    crate::core::output::action("built", output.display());
    Ok(())
}

fn external_artifact_path(
    directory: &Path,
    target: &Target,
    kind: crate::toolchain::rider::RiderKind,
) -> PathBuf {
    let suffix = match kind {
        crate::toolchain::rider::RiderKind::Java | crate::toolchain::rider::RiderKind::Kotlin => {
            ".jar"
        }
        crate::toolchain::rider::RiderKind::Python => ".py",
        crate::toolchain::rider::RiderKind::JavaScript
        | crate::toolchain::rider::RiderKind::TypeScript => ".js",
        crate::toolchain::rider::RiderKind::QSharp => ".dll",
        _ => "",
    };
    directory.join(format!("{}{suffix}", target.name))
}

fn compile(
    source: &Path,
    target: &Target,
    state: &BuildState,
    output_dir: &Path,
) -> Result<PathBuf> {
    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| Error::Config(format!("invalid source '{}'", source.display())))?;
    let object = output_dir.join(format!("{stem}.o"));
    let depfile = output_dir.join(format!("{stem}.d"));
    if object_needs_build(&object, source, &depfile) {
        let compiler = if is_cpp(target)
            || crate::toolchain::rider::for_source(source)
                .is_some_and(|rider| rider.kind == crate::toolchain::rider::RiderKind::Cpp)
        {
            crate::toolchain::detection::detect_cpp()
        } else {
            state.compiler.clone()
        };
        let mut command = Command::new(compiler);
        command
            .arg("-MMD")
            .arg("-MF")
            .arg(&depfile)
            .arg("-c")
            .arg(source)
            .arg("-o")
            .arg(&object);
        if state.configuration == "debug" {
            command.arg("-g").arg("-O0");
        } else {
            command.arg("-O2");
        }
        let is_cpp = is_cpp(target)
            || crate::toolchain::rider::for_source(source)
                .is_some_and(|rider| rider.kind == crate::toolchain::rider::RiderKind::Cpp);
        if is_cpp
            && !target
                .flags
                .iter()
                .any(|flag| flag.starts_with("-std=") || flag.starts_with("/std:"))
        {
            command.arg("-std=c++20");
        }
        command
            .args(&target.flags)
            .args(&state.compile_flags)
            .args(target.defines.iter().map(|define| format!("-D{define}")))
            .args(
                target
                    .include_dirs
                    .iter()
                    .map(|directory| format!("-I{}", directory.display())),
            );
        run(command)?;
        crate::core::output::action("compiled", source.display());
    }
    Ok(object)
}

fn artifact_path(directory: &Path, target: &Target) -> PathBuf {
    let prefix = match target.kind {
        TargetKind::StaticLibrary | TargetKind::SharedLibrary => "lib",
        _ => "",
    };
    let suffix = match target.kind {
        TargetKind::StaticLibrary => ".a",
        TargetKind::SharedLibrary => ".so",
        _ => "",
    };
    directory.join(format!("{prefix}{}{suffix}", target.name))
}

pub fn target_artifact_path(directory: &Path, target: &Target) -> PathBuf {
    target
        .sources
        .first()
        .and_then(|source| {
            rider_for_target(target).or_else(|| {
                crate::toolchain::rider::for_source(source.as_path()).map(|rider| rider.kind)
            })
        })
        .map(|rider| external_artifact_path(directory, target, rider))
        .unwrap_or_else(|| artifact_path(directory, target))
}

fn linker_for_target(target: &Target, c_linker: &str) -> String {
    if is_cpp(target)
        || target.sources.iter().any(|source| {
            crate::toolchain::rider::for_source(source)
                .is_some_and(|rider| rider.kind == crate::toolchain::rider::RiderKind::Cpp)
        })
    {
        crate::toolchain::detection::detect_cpp()
    } else {
        c_linker.to_string()
    }
}

fn is_cpp(target: &Target) -> bool {
    matches!(
        target.kind,
        TargetKind::Executable {
            language: Some(TargetLanguage::Cpp)
        }
    )
}

fn rider_for_target(target: &Target) -> Option<crate::toolchain::rider::RiderKind> {
    let language = match target.kind {
        TargetKind::Executable {
            language: Some(language),
        } => language,
        TargetKind::QSharpLibrary => return Some(crate::toolchain::rider::RiderKind::QSharp),
        _ => return None,
    };
    match language {
        TargetLanguage::Atom => Some(crate::toolchain::rider::RiderKind::Atom),
        TargetLanguage::Rust => Some(crate::toolchain::rider::RiderKind::Rust),
        TargetLanguage::Haskell => Some(crate::toolchain::rider::RiderKind::Haskell),
        TargetLanguage::C => Some(crate::toolchain::rider::RiderKind::C),
        TargetLanguage::Cpp => Some(crate::toolchain::rider::RiderKind::Cpp),
        TargetLanguage::D => Some(crate::toolchain::rider::RiderKind::D),
        TargetLanguage::Swift => Some(crate::toolchain::rider::RiderKind::Swift),
        TargetLanguage::JavaScript => Some(crate::toolchain::rider::RiderKind::JavaScript),
        TargetLanguage::TypeScript => Some(crate::toolchain::rider::RiderKind::TypeScript),
        TargetLanguage::Python => Some(crate::toolchain::rider::RiderKind::Python),
        TargetLanguage::Kotlin => Some(crate::toolchain::rider::RiderKind::Kotlin),
        TargetLanguage::QSharp => Some(crate::toolchain::rider::RiderKind::QSharp),
        TargetLanguage::Gradle => None,
        TargetLanguage::FSharp => None,
    }
}

fn atom_entry_source(target: &Target) -> Result<&Path> {
    if target.sources.len() != 1 {
        return Err(Error::Config(
            "Adam currently requires exactly one source file per Atom target".to_string(),
        ));
    }
    Ok(target.sources[0].as_path())
}

fn object_needs_build(object: &Path, source: &Path, depfile: &Path) -> bool {
    let Ok(object_time) = fs::metadata(object).and_then(|metadata| metadata.modified()) else {
        return true;
    };
    let source_newer = fs::metadata(source)
        .and_then(|metadata| metadata.modified())
        .map(|time| time > object_time)
        .unwrap_or(true);
    if source_newer || !depfile.exists() {
        return true;
    }
    fs::read_to_string(depfile)
        .ok()
        .map(|text| {
            text.split_whitespace().skip(1).any(|path| {
                fs::metadata(path.trim_end_matches('\\'))
                    .and_then(|metadata| metadata.modified())
                    .map(|time| time > object_time)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(true)
}

fn run(mut command: Command) -> Result<()> {
    command.stdin(Stdio::null());
    let display = format_command(&command);
    let status = command
        .status()
        .map_err(|error| Error::Process(format!("{display}: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Process(format!("{display} exited with {status}")))
    }
}

fn format_command(command: &Command) -> String {
    format!("{:?}", command)
}

impl Clone for BuildState {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            build_dir: self.build_dir.clone(),
            configuration: self.configuration.clone(),
            compiler: self.compiler.clone(),
            linker: self.linker.clone(),
            archiver: self.archiver.clone(),
            compile_flags: self.compile_flags.clone(),
        }
    }
}
