// Project type detection + prefilled step plans. Pure file inspection — never
// executes anything. Verdicts for these steps come later from the pipeline.

use crate::types::{Gate, Plan, ProjectKind, StepId, StepKind, StepOverride, StepPlan};
use std::path::Path;

const DEFAULT_TIMEOUT_SECS: u64 = 900;

fn step(
    id: StepId,
    label: &str,
    command: &[&str],
    cwd: &Path,
    gate: Gate,
    kind: StepKind,
    depends_on: &[StepId],
) -> StepPlan {
    StepPlan {
        id,
        label: label.to_string(),
        command: command.iter().map(|s| s.to_string()).collect(),
        cwd: cwd.to_path_buf(),
        gate,
        kind,
        depends_on: depends_on.to_vec(),
        timeout_secs: DEFAULT_TIMEOUT_SECS,
    }
}

pub fn detect(path: &Path) -> Result<Plan, String> {
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    if path.is_file() {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("exe") => Ok(exe_plan(path)),
            _ => Err(format!("not an .exe file: {}", path.display())),
        }
    } else {
        // Detection order per plan: Rust > NodeWeb > StaticHtml > Python > Unknown.
        if path.join("Cargo.toml").exists() {
            Ok(rust_plan(path))
        } else if path.join("package.json").exists() {
            Ok(node_plan(path))
        } else if path.join("index.html").exists() {
            Ok(static_html_plan(path))
        } else if python_project(path) {
            Ok(python_plan(path))
        } else {
            Ok(unknown_plan(path))
        }
    }
}

fn exe_plan(exe: &Path) -> Plan {
    let root = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
    Plan {
        project_path: root.clone(),
        kind: ProjectKind::Exe,
        steps: vec![step(
            StepId::UiSmoke,
            "UI Smoke",
            &[],
            &root,
            Gate::Soft,
            StepKind::UiSmoke,
            &[],
        )],
        exe_path: Some(exe.to_path_buf()),
    }
}

fn rust_plan(dir: &Path) -> Plan {
    let cargo_text = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
    let mut steps = vec![
        step(
            StepId::Build,
            "Build",
            &["cargo", "build", "--release"],
            dir,
            Gate::Hard,
            StepKind::Build,
            &[],
        ),
        step(
            StepId::UnitTests,
            "Unit Tests",
            &["cargo", "test", "--release"],
            dir,
            Gate::Hard,
            StepKind::Test,
            &[StepId::Build],
        ),
        step(
            StepId::Lint,
            "Lint",
            &["cargo", "clippy", "--", "-D", "warnings"],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ),
        step(
            StepId::Format,
            "Format",
            &["cargo", "fmt", "--check"],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ),
    ];
    // UiSmoke only when there is something to launch: [[bin]], src/main.rs or src/bin/.
    let has_bin = cargo_text.lines().any(|l| l.trim().starts_with("[[bin]]"))
        || dir.join("src").join("main.rs").exists()
        || dir.join("src").join("bin").exists();
    let mut exe_path = None;
    if has_bin {
        // v1: use the [package] name (first `name =` outside comments/sections).
        // Unparseable name -> no exe_path; pipeline degrades gracefully.
        if let Some(name) = crate_name(&cargo_text) {
            exe_path = Some(dir.join("target").join("release").join(format!("{name}.exe")));
        }
        steps.push(step(
            StepId::UiSmoke,
            "UI Smoke",
            &[],
            dir,
            Gate::Soft,
            StepKind::UiSmoke,
            &[StepId::Build],
        ));
    }
    Plan {
        project_path: dir.to_path_buf(),
        kind: ProjectKind::Rust,
        steps,
        exe_path,
    }
}

fn crate_name(cargo_toml_text: &str) -> Option<String> {
    for line in cargo_toml_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            if key.trim() == "name" {
                let v = val.trim().trim_matches('"');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn node_plan(dir: &Path) -> Plan {
    let text = match std::fs::read_to_string(dir.join("package.json")) {
        Ok(t) => t,
        Err(_) => return unknown_plan(dir),
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return unknown_plan(dir),
    };
    let mut steps = Vec::new();
    let scripts = value.get("scripts").and_then(|s| s.as_object());
    let has_build = scripts.and_then(|s| s.get("build")).is_some();
    // npm's default placeholder script is `echo "Error: no test specified" && exit 1`.
    let has_real_test = scripts
        .and_then(|s| s.get("test"))
        .and_then(|v| v.as_str())
        .map(|t| !t.contains("no test specified"))
        .unwrap_or(false);
    let has_lint = scripts.and_then(|s| s.get("lint")).is_some();

    if has_build {
        steps.push(step(
            StepId::Build,
            "Build",
            &["npm", "run", "build"],
            dir,
            Gate::Hard,
            StepKind::Build,
            &[],
        ));
    }
    if has_real_test {
        steps.push(step(
            StepId::UnitTests,
            "Unit Tests",
            &["npm", "test"],
            dir,
            Gate::Hard,
            StepKind::Test,
            &[StepId::Build],
        ));
    }
    if dir.join("tsconfig.json").exists() {
        steps.push(step(
            StepId::Typecheck,
            "Typecheck",
            &["npx", "tsc", "--noEmit"],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ));
    }
    if has_lint {
        steps.push(step(
            StepId::Lint,
            "Lint",
            &["npm", "run", "lint"],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ));
    }
    // Web smoke (Playwright, optional) when an HTML entry exists.
    let html_entry = dir.join("index.html").exists() || dir.join("dist").join("index.html").exists();
    if html_entry {
        let deps: Vec<StepId> = if has_build {
            vec![StepId::Build]
        } else {
            vec![]
        };
        steps.push(step(
            StepId::UiSmoke,
            "UI Smoke",
            &[],
            dir,
            Gate::Soft,
            StepKind::UiSmoke,
            &deps,
        ));
    }
    Plan {
        project_path: dir.to_path_buf(),
        kind: ProjectKind::NodeWeb,
        steps,
        exe_path: None,
    }
}

fn static_html_plan(dir: &Path) -> Plan {
    Plan {
        project_path: dir.to_path_buf(),
        kind: ProjectKind::StaticHtml,
        steps: vec![step(
            StepId::UiSmoke,
            "UI Smoke",
            &[],
            dir,
            Gate::Soft,
            StepKind::UiSmoke,
            &[],
        )],
        exe_path: None,
    }
}

fn python_project(dir: &Path) -> bool {
    dir.join("pyproject.toml").exists() || dir.join("requirements.txt").exists() || has_py_file(dir)
}

fn has_py_file(dir: &Path) -> bool {
    const SKIP_DIRS: [&str; 8] = [
        "node_modules",
        "target",
        ".git",
        "app-data",
        "dist",
        "build",
        ".venv",
        "venv",
    ];
    let mut stack: Vec<(std::path::PathBuf, u32)> = vec![(dir.to_path_buf(), 0)];
    while let Some((path, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&path) {
            for entry in rd.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_file() {
                        if let Some(ext) = entry.path().extension() {
                            if ext.to_str().map(|s| s.eq_ignore_ascii_case("py"))
                                .unwrap_or(false)
                            {
                                return true;
                            }
                        }
                    } else if ft.is_dir() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if !SKIP_DIRS.contains(&name.as_str()) {
                            stack.push((entry.path(), depth + 1));
                        }
                    }
                }
            }
        }
    }
    false
}

fn python_plan(dir: &Path) -> Plan {
    let mut deps = String::new();
    for f in ["requirements.txt", "pyproject.toml"] {
        if let Ok(t) = std::fs::read_to_string(dir.join(f)) {
            deps.push_str(&t);
            deps.push('\n');
        }
    }
    let mut steps = Vec::new();
    // v1: substring match on dep manifests; pytest/tests-dir both enable the test step.
    let has_pytest = deps.contains("pytest") || dir.join("tests").exists();
    if has_pytest {
        steps.push(step(
            StepId::UnitTests,
            "Unit Tests",
            &["python", "-m", "pytest"],
            dir,
            Gate::Hard,
            StepKind::Test,
            &[],
        ));
    }
    if deps.contains("mypy") {
        steps.push(step(
            StepId::Typecheck,
            "Typecheck",
            &["mypy", "."],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ));
    }
    if deps.contains("ruff") {
        steps.push(step(
            StepId::Lint,
            "Lint",
            &["ruff", "check", "."],
            dir,
            Gate::Soft,
            StepKind::Check,
            &[],
        ));
    }
    Plan {
        project_path: dir.to_path_buf(),
        kind: ProjectKind::Python,
        steps,
        exe_path: None,
    }
}

fn unknown_plan(path: &Path) -> Plan {
    Plan {
        project_path: path.to_path_buf(),
        kind: ProjectKind::Unknown,
        steps: vec![],
        exe_path: None,
    }
}

pub fn apply_overrides(plan: &mut Plan, overrides: &[StepOverride]) {
    for ov in overrides {
        if let Some(s) = plan.steps.iter_mut().find(|s| s.id == ov.id) {
            s.command = ov.command.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tb_test_detect_{}", name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn detects_rust_project() {
        let dir = temp_dir("rust");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fixture_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::Rust);

        let build = plan.steps.iter().find(|s| s.id == StepId::Build).unwrap();
        assert_eq!(build.gate, Gate::Hard);
        assert_eq!(build.command, vec!["cargo", "build", "--release"]);
        assert_eq!(build.cwd, dir);

        let tests = plan.steps.iter().find(|s| s.id == StepId::UnitTests).unwrap();
        assert_eq!(tests.gate, Gate::Hard);
        assert_eq!(tests.command, vec!["cargo", "test", "--release"]);
        assert!(tests.depends_on.contains(&StepId::Build));

        assert!(plan.steps.iter().any(|s| s.id == StepId::Lint && s.gate == Gate::Soft));
        assert!(plan.steps.iter().any(|s| s.id == StepId::Format && s.gate == Gate::Soft));

        let smoke = plan.steps.iter().find(|s| s.id == StepId::UiSmoke).unwrap();
        assert_eq!(smoke.gate, Gate::Soft);
        assert!(smoke.depends_on.contains(&StepId::Build));
        assert_eq!(
            plan.exe_path.as_deref(),
            Some(dir.join("target").join("release").join("fixture_app.exe").as_path())
        );
    }

    #[test]
    fn detects_node_project() {
        let dir = temp_dir("node");
        fs::write(
            dir.join("package.json"),
            r#"{"name":"webapp","scripts":{"build":"vite build","test":"vitest run","lint":"eslint ."},"devDependencies":{"vite":"^5"}}"#,
        )
        .unwrap();
        fs::write(dir.join("tsconfig.json"), "{}").unwrap();

        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::NodeWeb);
        assert_eq!(plan.steps.len(), 4);

        let build = plan.steps.iter().find(|s| s.id == StepId::Build).unwrap();
        assert_eq!(build.gate, Gate::Hard);
        assert_eq!(build.command, vec!["npm", "run", "build"]);

        let tests = plan.steps.iter().find(|s| s.id == StepId::UnitTests).unwrap();
        assert_eq!(tests.gate, Gate::Hard);
        assert_eq!(tests.command, vec!["npm", "test"]);
        assert!(tests.depends_on.contains(&StepId::Build));

        let tsc = plan.steps.iter().find(|s| s.id == StepId::Typecheck).unwrap();
        assert_eq!(tsc.gate, Gate::Soft);
        assert_eq!(tsc.command, vec!["npx", "tsc", "--noEmit"]);

        let lint = plan.steps.iter().find(|s| s.id == StepId::Lint).unwrap();
        assert_eq!(lint.gate, Gate::Soft);
        assert_eq!(lint.command, vec!["npm", "run", "lint"]);
    }

    #[test]
    fn detects_static_html() {
        let dir = temp_dir("html");
        fs::write(dir.join("index.html"), "<html></html>").unwrap();

        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::StaticHtml);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].id, StepId::UiSmoke);
        assert_eq!(plan.steps[0].gate, Gate::Soft);
        assert!(plan.steps[0].depends_on.is_empty());
    }

    #[test]
    fn detects_python_with_pytest() {
        let dir = temp_dir("py");
        fs::write(dir.join("requirements.txt"), "pytest==8.0.0\n").unwrap();

        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::Python);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].id, StepId::UnitTests);
        assert_eq!(plan.steps[0].gate, Gate::Hard);
        assert_eq!(plan.steps[0].command, vec!["python", "-m", "pytest"]);
    }

    #[test]
    fn detects_exe() {
        let dir = temp_dir("exe");
        let exe = dir.join("app.exe");
        fs::write(&exe, b"MZ").unwrap();

        let plan = detect(&exe).unwrap();
        assert_eq!(plan.kind, ProjectKind::Exe);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].id, StepId::UiSmoke);
        assert_eq!(plan.steps[0].gate, Gate::Soft);
        assert_eq!(plan.exe_path.as_deref(), Some(exe.as_path()));
    }

    #[test]
    fn detects_unknown_empty_dir() {
        let dir = temp_dir("empty");
        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::Unknown);
        assert!(plan.steps.is_empty());
        assert!(plan.exe_path.is_none());
    }

    #[test]
    fn detects_path_with_spaces() {
        let dir = temp_dir("my project");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"spacy_app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

        let plan = detect(&dir).unwrap();
        assert_eq!(plan.kind, ProjectKind::Rust);
        assert_eq!(plan.project_path, dir);
        assert!(plan.steps.iter().all(|s| s.cwd == dir));
    }

    #[test]
    fn apply_overrides_replaces_command() {
        let dir = temp_dir("override");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"ovr_app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

        let mut plan = detect(&dir).unwrap();
        let ov = StepOverride {
            id: StepId::Build,
            command: vec!["cargo".to_string(), "build".to_string()],
        };
        apply_overrides(&mut plan, &[ov]);
        let build = plan.steps.iter().find(|s| s.id == StepId::Build).unwrap();
        assert_eq!(build.command, vec!["cargo", "build"]);
    }
}