//! Keeps the agent skills in `skills/` consistent with COMPATIBILITY.md, llms.txt and the READMEs.
//!
//! COMPATIBILITY.md is the source of truth for versions. Checked:
//! - every `skills/<name>/SKILL.md` has `name: <name>` and a description, and is listed in
//!   `skills/README.md`;
//! - relative links in the skills resolve, including `#anchors` into Markdown files;
//! - every pinned npm version, `just fetch` version, mistlib-unity Git ref and Unity log line in
//!   the skills, READMEs and llms.txt matches COMPATIBILITY.md;
//! - the Unity skill names both packages with their versions and APIs, and keeps the first
//!   exchange (check A) and repeated Play Mode (check B) as separate checks;
//! - the READMEs and llms.txt point at the skills;
//! - CONNECTIVITY.md and AGENTS.md follow the same pins, and their relative links resolve;
//! - the three crates share one version, and COMPATIBILITY.md publishes it as the npm `latest`
//!   or `beta` version, so the documents never lag behind the code they describe.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const SKILLS: &str = "skills";
const COMPATIBILITY: &str = "COMPATIBILITY.md";
const GUIDES: [&str; 4] = ["README.md", "README.ja.md", "README.zh.md", "llms.txt"];
const UNITY_SKILL: &str = "mistlib-unity";
/// Other documents whose pins and relative links are checked.
const DOCUMENTS: [&str; 2] = ["CONNECTIVITY.md", "AGENTS.md"];
const CRATES: [&str; 3] = ["mistlib-core", "mistlib-native", "mistlib-wasm"];

/// Versions published in COMPATIBILITY.md.
#[derive(Debug, PartialEq)]
struct Versions {
    npm_latest: String,
    npm_beta: String,
    unity_package: String,
    unity_engine: String,
    wrapper_package: String,
    wrapper_engine: String,
}

fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    if !line.starts_with('|') {
        return Vec::new();
    }
    line.trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// The first backticked token in `text` that starts with a digit.
fn first_version(text: &str) -> Option<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_string)
}

fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let rest = if let Some(rest) = text.strip_prefix(&format!("{heading}\n")) {
        rest
    } else if let Some(start) = text.find(&format!("\n{heading}\n")) {
        &text[start + heading.len() + 2..]
    } else {
        return "";
    };
    match rest.find("\n## ") {
        Some(end) => &rest[..end],
        None => rest,
    }
}

fn versions(compatibility: &str) -> Result<Versions, String> {
    let mut npm_latest = None;
    let mut npm_beta = None;
    for row in section(compatibility, "## Published packages")
        .lines()
        .map(cells)
    {
        if row.len() < 2 {
            continue;
        }
        if row[0].contains("`latest` tag") {
            npm_latest = first_version(&row[1]);
        } else if row[0].contains("`beta` tag") {
            npm_beta = first_version(&row[1]);
        }
    }
    let mut package = None;
    let mut engine = None;
    for row in section(compatibility, "## Unity packages")
        .lines()
        .map(cells)
    {
        if row.len() < 3 {
            continue;
        }
        let pair = || (first_version(&row[1]), first_version(&row[2]));
        match row[0].as_str() {
            "Package version" => package = Some(pair()),
            "Engine" => engine = Some(pair()),
            _ => {}
        }
    }
    let missing = |what: &str| format!("{COMPATIBILITY}: no version for {what}");
    let (wrapper_package, unity_package) = package.ok_or_else(|| missing("Unity packages"))?;
    let (wrapper_engine, unity_engine) = engine.ok_or_else(|| missing("Unity engines"))?;
    Ok(Versions {
        npm_latest: npm_latest.ok_or_else(|| missing("npm latest"))?,
        npm_beta: npm_beta.ok_or_else(|| missing("npm beta"))?,
        unity_package: unity_package.ok_or_else(|| missing("mistlib-unity package"))?,
        unity_engine: unity_engine.ok_or_else(|| missing("mistlib-unity engine"))?,
        wrapper_package: wrapper_package.ok_or_else(|| missing("wrapper package"))?,
        wrapper_engine: wrapper_engine.ok_or_else(|| missing("wrapper engine"))?,
    })
}

/// Every token that follows `prefix`, up to a character that cannot be part of a version.
fn after<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.match_indices(prefix)
        .map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
                .unwrap_or(rest.len());
            rest[..end].trim_end_matches('.')
        })
        .collect()
}

/// Version pins in `text` that disagree with COMPATIBILITY.md.
fn pin_problems(name: &str, text: &str, v: &Versions) -> Vec<String> {
    let mut problems = Vec::new();
    let mut expect = |what: &str, found: &str, allowed: &[&str]| {
        if !allowed.contains(&found) {
            problems.push(format!(
                "{name}: {what} {found}, expected one of {allowed:?}"
            ));
        }
    };
    for found in after(text, "@tik-choco/mistlib@") {
        expect("npm pin", found, &[&v.npm_latest, &v.npm_beta]);
    }
    for found in after(text, "just fetch ") {
        expect("`just fetch`", found, &[&v.wrapper_engine]);
    }
    for found in after(text, "com.tik-choco.mistlib#v") {
        expect("mistlib-unity Git ref", found, &[&v.unity_package]);
    }
    // `MistLib <version> initialized` is the Unity wrapper's log line; skip other `MistLib …` text.
    for found in after(text, "`MistLib ")
        .into_iter()
        .filter(|found| found.starts_with(|c: char| c.is_ascii_digit()))
    {
        expect("Unity log version", found, &[&v.wrapper_engine]);
    }
    problems
}

/// GitHub-style heading anchors of a Markdown file.
fn anchors(text: &str) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        let hashes = line.chars().take_while(|&c| c == '#').count();
        if fenced || !(1..=6).contains(&hashes) || !line[hashes..].starts_with(' ') {
            continue;
        }
        let mut anchor = String::new();
        for c in line[hashes..].trim().to_lowercase().chars() {
            if c == ' ' {
                anchor.push('-');
            } else if c.is_alphanumeric() || c == '-' || c == '_' {
                anchor.push(c);
            }
        }
        result.insert(anchor);
    }
    result
}

fn link_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("](") {
        rest = &rest[start + 2..];
        let end = rest.find(')').unwrap_or(rest.len());
        if let Some(target) = rest[..end].split_whitespace().next() {
            targets.push(target.to_string());
        }
        rest = &rest[end..];
    }
    targets
}

fn link_problems(name: &str, file: &Path, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let dir = file.parent().unwrap_or(Path::new("."));
    for target in link_targets(text) {
        if target.contains("://") || target.starts_with("mailto:") {
            continue;
        }
        let (path, anchor) = match target.split_once('#') {
            Some((path, anchor)) => (path, Some(anchor)),
            None => (target.as_str(), None),
        };
        let linked = if path.is_empty() {
            file.to_path_buf()
        } else {
            dir.join(path)
        };
        if !linked.exists() {
            problems.push(format!("{name}: link {target} does not exist"));
            continue;
        }
        if let Some(anchor) = anchor {
            let headings = if path.is_empty() {
                anchors(text)
            } else {
                anchors(&std::fs::read_to_string(&linked).unwrap_or_default())
            };
            if !headings.contains(&anchor.to_lowercase()) {
                problems.push(format!("{name}: link {target} has no such heading"));
            }
        }
    }
    problems
}

/// Returns `(name, description)` from the YAML front matter.
fn front_matter(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix("---\n")?;
    let end = body.find("\n---\n")?;
    let mut name = None;
    let mut description = None;
    for line in body[..end].lines() {
        if let Some(value) = line.strip_prefix("name:") {
            name = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("description:") {
            description = Some(value.trim().to_string());
        }
    }
    Some((name?, description?))
}

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn unity_problems(text: &str, v: &Versions) -> Vec<String> {
    let name = format!("{SKILLS}/{UNITY_SKILL}/SKILL.md");
    let mut problems = Vec::new();
    let required = [
        format!("`{}`", v.wrapper_package),
        format!("`{}`", v.unity_package),
        format!("`{}`", v.wrapper_engine),
        format!("`{}`", v.unity_engine),
        "MistLib.MistEngine".to_string(),
        "TikChoco.MistLib.MistClient".to_string(),
        "com.tik-choco.mistlib".to_string(),
        "## 2. Check A".to_string(),
        "## 3. Check B".to_string(),
    ];
    for needle in required {
        if !text.contains(&needle) {
            problems.push(format!("{name}: missing {needle}"));
        }
    }
    problems
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn check(root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let v = match versions(&read(&root.join(COMPATIBILITY))) {
        Ok(v) => v,
        Err(problem) => return vec![problem],
    };

    let index = read(&root.join(SKILLS).join("README.md"));
    problems.extend(link_problems(
        "skills/README.md",
        &root.join(SKILLS).join("README.md"),
        &index,
    ));
    problems.extend(pin_problems("skills/README.md", &index, &v));

    let mut skills = Vec::new();
    for entry in std::fs::read_dir(root.join(SKILLS)).expect("skills directory") {
        let path = entry.expect("skills entry").path();
        if path.is_dir() {
            skills.push(path);
        }
    }
    skills.sort();
    if skills.is_empty() {
        problems.push(format!("{SKILLS}: no skills"));
    }
    for dir in &skills {
        let directory = dir.file_name().unwrap().to_string_lossy().to_string();
        let file = dir.join("SKILL.md");
        let name = format!("{SKILLS}/{directory}/SKILL.md");
        let Ok(text) = std::fs::read_to_string(&file) else {
            problems.push(format!("{name}: missing"));
            continue;
        };
        match front_matter(&text) {
            None => problems.push(format!("{name}: no name/description front matter")),
            Some((skill, description)) => {
                if skill != directory || !valid_skill_name(&skill) {
                    problems.push(format!(
                        "{name}: name {skill:?} must equal the directory name"
                    ));
                }
                if description.is_empty() || description.len() > 1024 {
                    problems.push(format!("{name}: description must be 1-1024 characters"));
                }
            }
        }
        if !index.contains(&format!("]({directory}/SKILL.md)")) {
            problems.push(format!("skills/README.md: does not list {directory}"));
        }
        problems.extend(link_problems(&name, &file, &text));
        problems.extend(pin_problems(&name, &text, &v));
        if directory == UNITY_SKILL {
            problems.extend(unity_problems(&text, &v));
        }
    }
    if !skills.iter().any(|dir| dir.ends_with(UNITY_SKILL)) {
        problems.push(format!("{SKILLS}: no {UNITY_SKILL} skill"));
    }

    for guide in GUIDES {
        let text = read(&root.join(guide));
        problems.extend(pin_problems(guide, &text, &v));
        if !text.contains("skills/README.md") {
            problems.push(format!("{guide}: does not link to skills/README.md"));
        }
    }
    for document in DOCUMENTS {
        let file = root.join(document);
        let text = read(&file);
        problems.extend(link_problems(document, &file, &text));
        problems.extend(pin_problems(document, &text, &v));
    }
    let crates: Vec<(String, Option<String>)> = CRATES
        .iter()
        .map(|name| {
            let manifest = format!("{name}/Cargo.toml");
            let version = package_version(&read(&root.join(&manifest)));
            (manifest, version)
        })
        .collect();
    problems.extend(crate_version_problems(&crates, &v));
    problems
}

/// The `version` of the `[package]` table in a Cargo manifest.
fn package_version(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some(value) = line.strip_prefix("version") {
                let value = value.trim_start().strip_prefix('=')?.trim();
                return Some(value.trim_matches('"').to_string());
            }
        }
    }
    None
}

/// The crates must share one version that COMPATIBILITY.md lists as published on npm.
/// The release process rewrites the pins and COMPATIBILITY.md in the commit that bumps the crates.
fn crate_version_problems(crates: &[(String, Option<String>)], v: &Versions) -> Vec<String> {
    let mut problems = Vec::new();
    let published = [v.npm_latest.as_str(), v.npm_beta.as_str()];
    for (manifest, version) in crates {
        match version {
            None => problems.push(format!("{manifest}: no [package] version")),
            Some(version) if !published.contains(&version.as_str()) => problems.push(format!(
                "{manifest}: version {version} is not the npm latest or beta version in \
                 {COMPATIBILITY} {published:?}"
            )),
            Some(_) => {}
        }
    }
    problems
}

fn repository_root() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
    // The skills are absent when the crate is built from a published package.
    if root.join(SKILLS).is_dir() && root.join(COMPATIBILITY).is_file() {
        Some(root.to_path_buf())
    } else {
        None
    }
}

#[test]
fn skills_match_compatibility_and_guides() {
    let Some(root) = repository_root() else {
        return;
    };
    let problems = check(&root);
    let report = problems.join("\n");
    assert!(problems.is_empty(), "agent skill drift:\n{report}");
}

const FIXTURE: &str = "\
## Published packages

| Package | Version |
| --- | --- |
| npm `@tik-choco/mistlib`, `latest` tag | `1.0.0` |
| npm `@tik-choco/mistlib`, `beta` tag | `1.1.0-beta.1` |

## Unity packages

| | wrapper | mistlib-unity |
| --- | --- | --- |
| Package version | `0.2.0` | `1.0.0` |
| Engine | `1.1.0-beta.1`, from `just fetch 1.1.0-beta.1` | `1.0.0`, bundled |
";

#[test]
fn reads_versions_from_compatibility() {
    let v = versions(FIXTURE).expect("fixture versions");
    assert_eq!(
        v,
        Versions {
            npm_latest: "1.0.0".into(),
            npm_beta: "1.1.0-beta.1".into(),
            unity_package: "1.0.0".into(),
            unity_engine: "1.0.0".into(),
            wrapper_package: "0.2.0".into(),
            wrapper_engine: "1.1.0-beta.1".into(),
        }
    );
    assert!(versions("## Published packages\n").is_err());
}

#[test]
fn detects_stale_pins() {
    let v = versions(FIXTURE).expect("fixture versions");
    let current = "@tik-choco/mistlib@1.0.0 and @tik-choco/mistlib@1.1.0-beta.1/x.js, \
        `just fetch 1.1.0-beta.1`, com.tik-choco.mistlib#v1.0.0, `MistLib 1.1.0-beta.1 initialized`.";
    assert_eq!(pin_problems("ok", current, &v), Vec::<String>::new());

    let stale = "@tik-choco/mistlib@0.9.0 `just fetch 1.0.0` \
        com.tik-choco.mistlib#v0.9.0 `MistLib 1.0.0 initialized`";
    assert_eq!(pin_problems("stale", stale, &v).len(), 4);
}

#[test]
fn crate_versions_must_be_published_in_compatibility() {
    let v = versions(FIXTURE).expect("fixture versions");
    assert_eq!(
        package_version("[package]\nname = \"x\"\nversion = \"1.0.0\"\n[dependencies]\n"),
        Some("1.0.0".to_string())
    );
    assert_eq!(
        package_version("[dependencies]\nserde = { version = \"1.0\" }\n"),
        None
    );
    let crate_at = |version: Option<&str>| ("x/Cargo.toml".to_string(), version.map(String::from));
    let current = [crate_at(Some("1.1.0-beta.1")), crate_at(Some("1.0.0"))];
    assert!(crate_version_problems(&current, &v).is_empty());
    let drifted = [crate_at(Some("1.1.0-beta.2")), crate_at(None)];
    assert_eq!(crate_version_problems(&drifted, &v).len(), 2);
}

#[test]
fn checks_skill_metadata_and_links() {
    let text = "---\nname: mistlib-unity\ndescription: Use for Unity.\n---\n# Body\n";
    assert_eq!(
        front_matter(text),
        Some(("mistlib-unity".to_string(), "Use for Unity.".to_string()))
    );
    assert_eq!(front_matter("# No front matter\n"), None);
    assert!(valid_skill_name("mistlib-getting-started"));
    assert!(!valid_skill_name("MistLib"));
    assert!(!valid_skill_name("mistlib--unity"));

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let links =
        "[ok](Cargo.toml) [gone](missing.md) [web](https://example.invalid/x) [here](#body)";
    let text = format!("# Body\n{links}\n");
    let problems = link_problems("fixture", &manifest, &text);
    assert_eq!(problems, ["fixture: link missing.md does not exist"]);
}

#[test]
fn unity_skill_must_name_both_paths_and_both_checks() {
    let v = versions(FIXTURE).expect("fixture versions");
    let complete = "`0.2.0` `1.0.0` `1.1.0-beta.1` MistLib.MistEngine TikChoco.MistLib.MistClient \
        com.tik-choco.mistlib\n## 2. Check A\n## 3. Check B\n";
    assert!(unity_problems(complete, &v).is_empty());
    let one_path = "`1.0.0` TikChoco.MistLib.MistClient com.tik-choco.mistlib\n## 2. Check A\n";
    assert_eq!(unity_problems(one_path, &v).len(), 4);
}
