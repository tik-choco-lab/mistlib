//! Keeps README.ja.md and README.zh.md structurally in sync with README.md.
//!
//! Compared in order: `##`/`###` heading levels, fenced code block languages,
//! fenced code with comments removed, and relative links. Relative files must
//! exist, and in-page anchors must resolve to a heading and point at the same
//! section as in README.md. Prose and code comments are not compared, so
//! translations are free to word them differently, but every reader runs the
//! same code. `qa/package.py` checks that this code only uses the API that the
//! packaged WASM module exports.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const ENGLISH: &str = "README.md";
const TRANSLATIONS: [&str; 2] = ["README.ja.md", "README.zh.md"];

const FIELDS: [&str; 4] = ["headings", "code blocks", "code", "relative links"];
const HEADINGS: usize = 0;
const CODE_BLOCKS: usize = 1;
const CODE: usize = 2;
const LINKS: usize = 3;

/// The language-independent structure of a README, indexed like `FIELDS`.
type Outline = [Vec<String>; 4];

/// How comments are written in a fenced code block's language.
#[derive(Clone, Copy, PartialEq)]
enum Comments {
    /// `#` to the end of the line (shell, TOML, Python, YAML).
    Hash,
    /// `//` and `/* */` (JavaScript and other C-like languages).
    Slash,
    /// `<!-- -->`, plus `//` and `/* */` for inline scripts.
    Html,
    /// Compared verbatim (JSON, plain text, unknown languages).
    None,
}

fn comments(language: &str) -> Comments {
    match language.to_ascii_lowercase().as_str() {
        "sh" | "bash" | "shell" | "zsh" | "console" | "toml" | "python" | "py" | "yaml" | "yml"
        | "powershell" | "ps1" => Comments::Hash,
        "js" | "javascript" | "mjs" | "ts" | "typescript" | "rust" | "rs" | "c" | "cpp" | "cs"
        | "csharp" | "go" | "java" | "jsonc" | "kotlin" | "swift" => Comments::Slash,
        "html" | "htm" => Comments::Html,
        _ => Comments::None,
    }
}

/// Removes comments from one line of code. `block` carries an open `/* */` or
/// `<!-- -->` comment to the next line. Quotes are tracked per line so that
/// comment markers inside string literals (such as `wss://`) are kept.
fn strip_comments(line: &str, kind: Comments, block: &mut Option<&'static str>) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(end) = *block {
            match rest.find(end) {
                Some(i) => {
                    rest = &rest[i + end.len()..];
                    *block = None;
                    continue;
                }
                None => break,
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        if let Some(q) = quote {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            if c == '\\' && kind != Comments::Hash {
                if let Some(escaped) = rest.chars().next() {
                    out.push(escaped);
                    rest = &rest[escaped.len_utf8()..];
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match kind {
            Comments::Hash if c == '#' && out.chars().last().is_none_or(char::is_whitespace) => {
                break
            }
            Comments::Slash | Comments::Html if rest.starts_with("//") => break,
            Comments::Slash | Comments::Html if rest.starts_with("/*") => {
                *block = Some("*/");
                rest = &rest[2..];
                continue;
            }
            Comments::Html if rest.starts_with("<!--") => {
                *block = Some("-->");
                rest = &rest[4..];
                continue;
            }
            _ => {}
        }
        if c == '"' || c == '\'' || (c == '`' && kind != Comments::Hash) {
            quote = Some(c);
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out.trim_end().to_string()
}

/// GitHub-style heading anchor.
fn slug(text: &str) -> String {
    let mut anchor = String::new();
    for c in text.trim().to_lowercase().chars() {
        if c == ' ' {
            anchor.push('-');
        } else if c.is_alphanumeric() || c == '-' || c == '_' {
            anchor.push(c);
        }
    }
    anchor
}

/// Returns the marker run and language when `line` is a code fence.
fn fence(line: &str) -> Option<(String, String)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let run: String = rest.chars().take_while(|&c| c == marker).collect();
    if run.len() < 3 {
        return None;
    }
    let language = rest[run.len()..].split_whitespace().next().unwrap_or("");
    Some((run, language.to_string()))
}

fn link_targets(line: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find("](") {
        rest = &rest[start + 2..];
        let end = rest.find(')').unwrap_or(rest.len());
        let inner = rest[..end].trim().trim_start_matches('<');
        if let Some(target) = inner.split_whitespace().next() {
            targets.push(target.trim_end_matches('>').to_string());
        }
        rest = &rest[end..];
    }
    targets
}

fn is_external(target: &str) -> bool {
    target.contains("://") || target.starts_with("mailto:")
}

/// Relative links must exist under one of `roots`.
fn outline(text: &str, roots: &[&Path]) -> (Outline, Vec<String>) {
    let mut result: Outline = Default::default();
    let mut errors = Vec::new();
    let mut anchors: HashMap<String, Option<usize>> = HashMap::new();
    let mut links = Vec::new();
    let mut open: Option<String> = None;
    let mut kind = Comments::None;
    let mut block = None;

    for (index, line) in text.lines().enumerate() {
        if let Some(marker) = open.clone() {
            if let Some((run, language)) = fence(line) {
                let closes = run.starts_with(&marker[..1]) && run.len() >= marker.len();
                if closes && language.is_empty() {
                    open = None;
                    continue;
                }
            }
            // Blank and comment-only lines carry no behavior.
            let code = strip_comments(line, kind, &mut block);
            if !code.trim().is_empty() {
                let number = result[CODE_BLOCKS].len();
                result[CODE].push(format!("block {number}: {}", code.trim_start()));
            }
            continue;
        }
        if let Some((run, language)) = fence(line) {
            kind = comments(&language);
            block = None;
            result[CODE_BLOCKS].push(language);
            open = Some(run);
            continue;
        }
        let hashes = line.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            let mut section = None;
            if hashes == 2 || hashes == 3 {
                result[HEADINGS].push("#".repeat(hashes));
                section = Some(result[HEADINGS].len() - 1);
            }
            let base = slug(line[hashes..].trim_end_matches('#'));
            let mut anchor = base.clone();
            let mut n = 0;
            while anchors.contains_key(&anchor) {
                n += 1;
                anchor = format!("{base}-{n}");
            }
            anchors.insert(anchor, section);
        }
        for target in link_targets(line) {
            links.push((index + 1, target));
        }
    }
    if let Some(marker) = open {
        errors.push(format!("code block opened with {marker} is never closed"));
    }

    for (number, target) in links {
        if is_external(&target) {
            continue;
        }
        if let Some(anchor) = target.strip_prefix('#') {
            // Anchor text is translated, so compare the section it points at.
            let section = anchors.get(&anchor.to_lowercase()).copied().flatten();
            if section.is_none() {
                errors.push(format!("line {number}: no ##/### heading for {target}"));
            }
            let key = format!("#section-{section:?}");
            result[LINKS].push(key);
            continue;
        }
        let path = target.split('#').next().unwrap_or("");
        // The language switcher legitimately links to the other two READMEs.
        if path == ENGLISH || TRANSLATIONS.contains(&path) {
            continue;
        }
        if !roots.iter().any(|root| root.join(path).exists()) {
            errors.push(format!("line {number}: {target} does not exist"));
        }
        result[LINKS].push(target);
    }
    (result, errors)
}

fn compare_field(name: &str, expected: &[String], actual: &[String]) -> Option<String> {
    let differs = actual.iter().zip(expected).position(|(a, b)| a != b);
    if let Some(i) = differs {
        let (found, wanted, item) = (&actual[i], &expected[i], i + 1);
        return Some(format!(
            "{name}: item {item} is {found:?}, expected {wanted:?}"
        ));
    }
    if actual.len() != expected.len() {
        let (found, wanted) = (actual.len(), expected.len());
        return Some(format!("{name}: {found} found, {wanted} expected"));
    }
    None
}

fn compare(english: &Outline, translation: &Outline) -> Vec<String> {
    let mut problems = Vec::new();
    for (field, name) in FIELDS.iter().enumerate() {
        if let Some(problem) = compare_field(name, &english[field], &translation[field]) {
            problems.push(problem);
        }
    }
    problems
}

fn read(root: &Path, name: &str) -> String {
    match std::fs::read_to_string(root.join(name)) {
        Ok(text) => text,
        Err(error) => panic!("{name}: {error}"),
    }
}

/// `docs` holds the READMEs; their relative links resolve against `root`, or
/// against `docs` itself because the overlay is laid out at the public root.
fn check(docs: &Path, root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let roots = [docs, root];
    let (english, errors) = outline(&read(docs, ENGLISH), &roots);
    for error in errors {
        problems.push(format!("{ENGLISH}: {error}"));
    }
    for name in TRANSLATIONS {
        let (translation, mut errors) = outline(&read(docs, name), &roots);
        errors.extend(compare(&english, &translation));
        for error in errors {
            problems.push(format!("{name}: {error}"));
        }
    }
    problems
}

fn repository_root() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
    // README.md is absent when the crate is built from a published package.
    if root.join(ENGLISH).is_file() {
        Some(root.to_path_buf())
    } else {
        None
    }
}

#[test]
fn translated_readmes_match_english_structure() {
    let root = match repository_root() {
        Some(root) => root,
        None => return,
    };
    // The upstream repository keeps the public READMEs in an overlay.
    let overlay = root.join("publish/overlay");
    let docs = if overlay.is_dir() { &overlay } else { &root };
    let problems = check(docs, &root);
    let report = problems.join("\n");
    assert!(problems.is_empty(), "README drift:\n{report}");
}

#[test]
fn detects_drift() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let english = "## A\n[t](#b)\n### B\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let (base, errors) = outline(english, &[root]);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(base[HEADINGS], ["##", "###"]);
    assert_eq!(base[CODE_BLOCKS], ["sh"]);
    assert_eq!(base[CODE], ["block 1: x"]);
    assert_eq!(base[LINKS], ["#section-Some(1)", "Cargo.toml"]);

    let translated = "## あ\n[t](#い)\n### い\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let (other, errors) = outline(translated, &[root]);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(compare(&base, &other).is_empty());

    let missing_heading = "## A\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let problems = compare(&base, &outline(missing_heading, &[root]).0);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(problems[0], "headings: 1 found, 2 expected");
    let expected = "relative links: item 1 is \"Cargo.toml\", expected \"#section-Some(1)\"";
    assert_eq!(problems[1], expected);

    let wrong_language = "## A\n[t](#b)\n### B\n```js\nx\n```\n[l](Cargo.toml)\n";
    let problems = compare(&base, &outline(wrong_language, &[root]).0);
    let expected = "code blocks: item 1 is \"js\", expected \"sh\"";
    assert_eq!(problems, [expected]);

    let (_, errors) = outline("## A\n[t](#nope)\n[f](missing.md)\n```\n", &[root]);
    assert_eq!(errors.len(), 3, "{errors:?}");
}

#[test]
fn compares_code_without_comments() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let code = |text: &str| outline(text, &[root]).0[CODE].clone();

    let english = "```sh\nnpm i a  # latest\n# note\n```\n```js\n\
        f(\"wss://r\", '#'); // say hi\n/* a\nb */ g(`//`);\n```\n";
    let translated = "```sh\nnpm i a # 最新\n\n```\n```js\n\
        f(\"wss://r\", '#'); // 挨拶\n/* あ\nい */ g(`//`);\n```\n";
    let expected = [
        "block 1: npm i a",
        "block 2: f(\"wss://r\", '#');",
        "block 2: g(`//`);",
    ];
    assert_eq!(code(english), expected);
    assert_eq!(code(translated), expected);

    let html = "```html\n<!-- c -->\n<script>\nx(\"a\\\"//\"); // c\n</script>\n```\n";
    assert_eq!(
        code(html),
        [
            "block 1: <script>",
            "block 1: x(\"a\\\"//\");",
            "block 1: </script>"
        ]
    );
    // `#` only starts a shell comment at a word boundary; JSON has no comments.
    assert_eq!(code("```sh\necho a#b\n```\n"), ["block 1: echo a#b"]);
    assert_eq!(
        code("```json\n{\"a\": 1} // x\n```\n"),
        ["block 1: {\"a\": 1} // x"]
    );

    let base = outline(english, &[root]).0;
    let stale = english.replace("g(`//`)", "h(`//`)");
    let problems = compare(&base, &outline(&stale, &[root]).0);
    let expected = "code: item 3 is \"block 2: h(`//`);\", expected \"block 2: g(`//`);\"";
    assert_eq!(problems, [expected]);
}
