// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The document renderer's program (AEGIS ADR-135 D1, clauses 1 and 5).
//!
//! `render.py` is written inline in the built-in agent's template. These tests
//! take it from there and run it under `python3`, with its input file and
//! `/workspace` moved into a temporary directory:
//!
//! - with a stand-in for `pandoc` that records how it was called: one file per
//!   format, the refusals, the date, the directories it writes in;
//! - with the real `pandoc` and `typst`, a PDF, a DOCX, an HTML and a Markdown
//!   file, each the same bytes twice. That test is ignored by default, because
//!   only the renderer's image carries both programs. Where they are
//!   installed, at the versions `docker/Dockerfile.document-renderer` names:
//!
//!   `cargo test -p aegis-orchestrator-core --test document_renderer_program_tests -- --ignored`

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde_json::{json, Value};

const DOCUMENT: &str = "# Harbour report\n\nThe lighthouse is lit.\n";

/// Records its arguments, its input, its directory and the environment the
/// program gave it under `$RECORD`, and writes the file `--output` names; it
/// fails as pandoc does when `$RECORD/fail` exists.
const STAND_IN: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$RECORD/args"
cat > "$RECORD/stdin"
pwd > "$RECORD/cwd"
printf '%s' "$HOME" > "$RECORD/home"
printf '%s' "$TMPDIR" > "$RECORD/tmpdir"
printf '%s' "${SOURCE_DATE_EPOCH-unset}" > "$RECORD/date"
if [ -e "$RECORD/fail" ]; then echo 'unknown reader' >&2; exit 21; fi
prev=''
for a in "$@"; do if [ "$prev" = --output ]; then out=$a; fi; prev=$a; done
printf 'rendered' > "$out"
"#;

/// The directory of the stand-in, written once and before any test starts a
/// process: a child forked while a script is open for writing would keep it
/// open, and running it would fail with "Text file busy".
fn stand_in() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("document-renderer-stand-in");
        std::fs::create_dir_all(&bin).unwrap();
        let pandoc = bin.join("pandoc");
        std::fs::write(&pandoc, STAND_IN).unwrap();
        std::fs::set_permissions(&pandoc, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    })
}

/// The program as the agent's template carries it.
fn program() -> String {
    let template = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../cli/templates/agents/aegis-document-renderer-agent.yaml");
    let agent: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(template).unwrap()).unwrap();
    let file = &agent["spec"]["program"]["files"][0];
    assert_eq!(file["path"].as_str(), Some("render.py"));
    file["content"].as_str().unwrap().to_string()
}

/// `program` with the constant `name = "from"` set to `to`.
fn moved(program: &str, name: &str, from: &str, to: &Path) -> String {
    let line = format!("{name} = \"{from}\"");
    let found = program.matches(&line).count();
    assert_eq!(found, 1, "the program has no {line}");
    program.replace(&line, &format!("{name} = \"{}\"", to.display()))
}

/// One run of the program: its directory, its exit code and its answer.
struct Run {
    dir: tempfile::TempDir,
    code: Option<i32>,
    answer: Value,
}

impl Run {
    fn workspace(&self) -> PathBuf {
        self.dir.path().join("workspace")
    }

    /// What the stand-in recorded as `name`, or nothing when it never ran.
    fn recorded(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join("record").join(name)).ok()
    }

    fn file(&self) -> PathBuf {
        let path = self.answer["path"].as_str();
        PathBuf::from(path.expect("the answer names a path"))
    }
}

struct Setup {
    stand_in: bool,
    workspace: bool,
    pandoc_fails: bool,
}

const USUAL: Setup = Setup {
    stand_in: true,
    workspace: true,
    pandoc_fails: false,
};

fn run(input: Value, setup: Setup) -> Run {
    let path = match std::env::var("PATH") {
        Ok(path) if setup.stand_in => format!("{}:{path}", stand_in().display()),
        Ok(path) => path,
        Err(e) => panic!("PATH is not readable: {e}"),
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("workspace");
    let record = root.join("record");
    let tmp = root.join("tmp");
    std::fs::create_dir(&record).unwrap();
    std::fs::create_dir(&tmp).unwrap();
    if setup.workspace {
        std::fs::create_dir(&workspace).unwrap();
    }
    if setup.pandoc_fails {
        std::fs::write(record.join("fail"), "").unwrap();
    }
    let input_file = root.join("input.json");
    std::fs::write(&input_file, input.to_string()).unwrap();
    let source = moved(&program(), "OUT_DIR", "/workspace", &workspace);
    let input_path = "/opt/aegis/program/input.json";
    let source = moved(&source, "INPUT", input_path, &input_file);
    let script = root.join("render.py");
    std::fs::write(&script, source).unwrap();

    let out = Command::new("python3")
        .arg(&script)
        .env("PATH", path)
        .env("RECORD", &record)
        .env("TMPDIR", &tmp)
        .env_remove("SOURCE_DATE_EPOCH")
        .output()
        .expect("python3 must be on PATH to run the renderer's program");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let answer = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "the program printed no JSON object ({e}): {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    Run {
        dir,
        code: out.status.code(),
        answer,
    }
}

/// Clause 1: each format is one file in the workspace, named by the title,
/// made by pandoc from the document on its standard input, and answered with
/// its path, size and format.
#[test]
fn each_format_is_one_file_in_the_workspace() {
    for (format, arguments) in [
        ("pdf", vec!["--pdf-engine=typst"]),
        ("docx", vec!["--to=docx"]),
        (
            "html",
            vec!["--to=html5", "--standalone", "--embed-resources"],
        ),
        ("md", vec!["--to=gfm", "--standalone"]),
    ] {
        let run = run(
            json!({"content": DOCUMENT, "format": format, "title": "Harbour report"}),
            USUAL,
        );
        assert_eq!(run.code, Some(0), "{format}: {}", run.answer);
        let file = run.workspace().join(format!("Harbour-report.{format}"));
        assert_eq!(
            run.answer,
            json!({"path": file, "size_bytes": "rendered".len(), "format": format})
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "rendered");
        assert_eq!(run.recorded("stdin").as_deref(), Some(DOCUMENT));

        let mut expected = vec!["--from=markdown".to_string(), "--output".to_string()];
        expected.push(file.display().to_string());
        expected.extend(arguments.iter().map(|a| a.to_string()));
        expected.push("--metadata".to_string());
        expected.push("title=Harbour report".to_string());
        let called: Vec<String> = run
            .recorded("args")
            .expect("pandoc was not called")
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(called, expected, "{format}");
    }
}

/// Clause 5: what cannot be rendered is refused with a sentence and exit 1,
/// before pandoc is called.
#[test]
fn a_document_it_cannot_render_is_refused_before_pandoc() {
    for (input, sentence) in [
        (
            json!({"content": DOCUMENT, "format": "odt"}),
            "format must be one of pdf, docx, html, md; got 'odt'",
        ),
        (
            json!({"content": " \n", "format": "pdf"}),
            "content is empty",
        ),
        (
            json!({"content": DOCUMENT, "format": "pdf", "title": 7}),
            "title must be text",
        ),
    ] {
        let run = run(input, USUAL);
        assert_eq!(run.code, Some(1), "{}", run.answer);
        assert_eq!(run.answer, json!({ "error": sentence }));
        assert_eq!(run.recorded("args"), None, "pandoc was called");
    }
}

/// Clause 5: pandoc's own refusal is answered with its words and exit 1.
#[test]
fn a_failing_pandoc_is_answered_with_its_words() {
    let run = run(
        json!({"content": DOCUMENT, "format": "html"}),
        Setup {
            pandoc_fails: true,
            ..USUAL
        },
    );
    assert_eq!(run.code, Some(1));
    assert_eq!(
        run.answer,
        json!({"error": "pandoc exited 21: unknown reader"})
    );
}

/// Clause 5: the document is dated by `created_at` alone, and pandoc works in
/// a directory of its own, never in the workspace.
#[test]
fn pandoc_is_given_the_date_and_a_directory_of_its_own() {
    for (created_at, date) in [
        (json!(1_766_620_800), "1766620800"),
        (json!(0), "0"),
        (json!(-1), "unset"),
        (json!(true), "unset"),
        (Value::Null, "unset"),
    ] {
        let run = run(
            json!({"content": DOCUMENT, "format": "pdf", "created_at": created_at}),
            USUAL,
        );
        assert_eq!(run.code, Some(0), "{}", run.answer);
        assert_eq!(run.recorded("date").as_deref(), Some(date), "{created_at}");
        let home = run.recorded("home").unwrap();
        assert_eq!(run.recorded("tmpdir").as_ref(), Some(&home));
        let own = std::fs::canonicalize(&home).unwrap();
        let cwd = run.recorded("cwd").unwrap();
        assert_eq!(std::fs::canonicalize(cwd.trim_end()).unwrap(), own);
        let tmp = std::fs::canonicalize(run.dir.path().join("tmp")).unwrap();
        assert!(own.starts_with(tmp), "{home} is not a directory of its own");
    }
}

/// Clause 5: with no workspace (the check of the sample input when the agent
/// is created) the file is written in the program's own directory.
#[test]
fn a_run_with_no_workspace_writes_in_its_own_directory() {
    let run = run(
        json!({"content": DOCUMENT, "format": "md"}),
        Setup {
            workspace: false,
            ..USUAL
        },
    );
    assert_eq!(run.code, Some(0), "{}", run.answer);
    let home = PathBuf::from(run.recorded("home").unwrap());
    assert_eq!(run.file(), home.join("document.md"));
    assert!(run.file().is_file());
    assert!(!run.workspace().exists());
}

/// Clauses 1 and 5 with the real programs: each format comes back as a file
/// of its kind that is not empty, and the same input is the same bytes.
#[test]
#[ignore = "needs pandoc and typst, which the renderer's image carries"]
fn the_real_programs_render_each_format_and_the_same_bytes_twice() {
    for (format, begins, holds) in [
        ("pdf", "%PDF-", "%%EOF"),
        ("docx", "PK\u{3}\u{4}", "word/document.xml"),
        ("html", "<!DOCTYPE html>", "The lighthouse is lit."),
        ("md", "", "The lighthouse is lit."),
    ] {
        let render = || {
            let run = run(
                json!({
                    "content": DOCUMENT,
                    "format": format,
                    "title": "Harbour report",
                    "created_at": 1_766_620_800,
                }),
                Setup {
                    stand_in: false,
                    ..USUAL
                },
            );
            assert_eq!(run.code, Some(0), "{format}: {}", run.answer);
            let bytes = std::fs::read(run.file()).unwrap();
            assert_eq!(run.answer["size_bytes"], json!(bytes.len()), "{format}");
            bytes
        };
        let first = render();
        assert!(
            first.starts_with(begins.as_bytes()),
            "{format}: the file does not begin with {begins:?}"
        );
        assert!(
            first.windows(holds.len()).any(|w| w == holds.as_bytes()),
            "{format}: the file does not hold {holds:?}"
        );
        assert!(
            first == render(),
            "{format}: a second render has other bytes"
        );
    }
}
