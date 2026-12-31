use crate::core::error::{Error, Result};
use crate::toolchain::rider::RiderKind;
use std::process::Command;

pub fn find(programs: &[&str]) -> String {
    programs
        .iter()
        .find(|program| Command::new(program).arg("--version").output().is_ok())
        .unwrap_or(&programs[0])
        .to_string()
}

pub fn require(programs: &[&str], description: &str) -> Result<String> {
    programs
        .iter()
        .find(|program| {
            Command::new(program)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        })
        .map(|program| (*program).to_string())
        .ok_or_else(|| Error::Config(format!("{description} was not found")))
}

pub fn detect_c() -> (String, String, String) {
    let compiler = find(&["cc", "clang", "gcc"]);
    let linker = compiler.clone();
    let archiver = find(&["ar", "llvm-ar"]);
    (compiler, linker, archiver)
}

pub fn detect_cpp() -> String {
    find(&["c++", "clang++", "g++"])
}

pub fn detect_rust() -> Result<String> {
    let rustc = find(&["rustc"]);
    let _ = Command::new(&rustc).arg("--version").output()?;
    Ok(rustc)
}

pub fn detect_rider(kind: RiderKind) -> Result<String> {
    let candidates: &[&str] = match kind {
        RiderKind::Atom => return detect_adam(),
        RiderKind::D => &["ldc2", "dmd", "gdc"],
        RiderKind::Go => &["go"],
        RiderKind::Java => &["javac"],
        RiderKind::CSharp => &["dotnet", "csc", "mcs"],
        RiderKind::QSharp => &["dotnet"],
        RiderKind::Swift => &["swiftc"],
        RiderKind::Zig => &["zig"],
        RiderKind::Python => &["python3", "python"],
        RiderKind::JavaScript => &["node"],
        RiderKind::TypeScript => &["tsc"],
        RiderKind::Kotlin => &["kotlinc"],
        RiderKind::Haskell => &["ghc"],
        RiderKind::Ruby => &["ruby"],
        RiderKind::FSharp => &["dotnet"],
        RiderKind::Lua => &["lua", "lua5.4", "lua5.3"],
        RiderKind::Php => &["php"],
        RiderKind::C | RiderKind::Cpp | RiderKind::Rust => {
            return Err(Error::Config(
                "Rider uses the native toolchain detector".to_string(),
            ));
        }
    };

    fn detect_adam() -> Result<String> {
        let compiler = std::env::var("ADAM").unwrap_or_else(|_| "adam".to_string());
        let output = Command::new(&compiler)
            .arg("--version")
            .output()
            .map_err(|error| {
                Error::Config(format!(
                    "Adam compiler '{compiler}' could not be started: {error}"
                ))
            })?;
        if !output.status.success() {
            return Err(Error::Config(format!(
                "Adam compiler '{compiler}' failed its --version check"
            )));
        }
        Ok(compiler)
    }
    let version_argument = if kind == RiderKind::Go {
        "version"
    } else {
        "--version"
    };
    candidates
        .iter()
        .find(|candidate| {
            Command::new(candidate)
                .arg(version_argument)
                .output()
                .is_ok_and(|output| output.status.success())
        })
        .map(|candidate| (*candidate).to_string())
        .ok_or_else(|| Error::Config(format!("toolchain for {:?} Rider was not found", kind)))
}
