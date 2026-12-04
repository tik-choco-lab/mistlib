//! Keeps README.ja.md and README.zh.md structurally in sync with README.md.
//!
//! Compared in order: `##`/`###` heading levels, fenced code block languages,
//! and relative links. Relative files must exist, and in-page anchors must
//! resolve to a heading and point at the same section as in README.md.
//! Prose is not compared, so translations are free to word things differently.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const ENGLISH: &str = "README.md";
const TRANSLATIONS: [&str; 2] = ["README.ja.md", "README.zh.md"];

const FIELDS: [&str; 3] = ["headings", "code blocks", "relative links"];
const HEADINGS: usize = 0;
const CODE_BLOCKS: usize = 1;
const LINKS: usize = 2;

/// The language-independent structure of a README, indexed like `FIELDS`.
type Outline = [Vec<String>; 3];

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

fn outline(text: &str, root: &Path) -> (Outline, Vec<String>) {
    let mut result: Outline = Default::default();
    let mut errors = Vec::new();
    let mut anchors: HashMap<String, Option<usize>> = HashMap::new();
    let mut links = Vec::new();
    let mut open: Option<String> = None;

    for (index, line) in text.lines().enumerate() {
        if let Some(marker) = open.clone() {
            if let Some((run, language)) = fence(line) {
                let closes = run.starts_with(&marker[..1]) && run.len() >= marker.len();
                if closes && language.is_empty() {
                    open = None;
                }
            }
            continue;
        }
        if let Some((run, language)) = fence(line) {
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
        if !root.join(path).exists() {
            errors.push(format!("line {number}: {target} does not exist"));
        }
        result[LINKS].push(target);
    }
    (result, errors)
}

fn compare_field(name: &str, expected: &[String], actual: &[String]) -> Option<String> {
    if actual.len() != expected.len() {
        let (found, wanted) = (actual.len(), expected.len());
        return Some(format!("{name}: {found} found, {wanted} expected"));
    }
    let i = actual.iter().zip(expected).position(|(a, b)| a != b)?;
    let (found, wanted, item) = (&actual[i], &expected[i], i + 1);
    Some(format!(
        "{name}: item {item} is {found:?}, expected {wanted:?}"
    ))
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

fn check(root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let (english, errors) = outline(&read(root, ENGLISH), root);
    for error in errors {
        problems.push(format!("{ENGLISH}: {error}"));
    }
    for name in TRANSLATIONS {
        let (translation, mut errors) = outline(&read(root, name), root);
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
    let problems = check(&root);
    let report = problems.join("\n");
    assert!(problems.is_empty(), "README drift:\n{report}");
}

#[test]
fn detects_drift() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let english = "## A\n[t](#b)\n### B\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let (base, errors) = outline(english, root);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(base[HEADINGS], ["##", "###"]);
    assert_eq!(base[CODE_BLOCKS], ["sh"]);
    assert_eq!(base[LINKS], ["#section-Some(1)", "Cargo.toml"]);

    let translated = "## あ\n[t](#い)\n### い\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let (other, errors) = outline(translated, root);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(compare(&base, &other).is_empty());

    let missing_heading = "## A\n```sh\nx\n```\n[l](Cargo.toml)\n";
    let problems = compare(&base, &outline(missing_heading, root).0);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(problems[0], "headings: 1 found, 2 expected");
    assert_eq!(problems[1], "relative links: 1 found, 2 expected");

    let wrong_language = "## A\n[t](#b)\n### B\n```js\nx\n```\n[l](Cargo.toml)\n";
    let problems = compare(&base, &outline(wrong_language, root).0);
    let expected = "code blocks: item 1 is \"js\", expected \"sh\"";
    assert_eq!(problems, [expected]);

    let (_, errors) = outline("## A\n[t](#nope)\n[f](missing.md)\n```\n", root);
    assert_eq!(errors.len(), 3, "{errors:?}");
}
