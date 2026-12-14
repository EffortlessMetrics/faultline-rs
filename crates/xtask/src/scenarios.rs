//! Scenario atlas verification logic.
//!
//! Compares test function names found in workspace source files against
//! entries listed in `docs/scenarios/scenario_index.md`. Reports the
//! symmetric difference: tests missing from the index and index entries
//! referencing tests that no longer exist.

use std::collections::BTreeSet;
use std::path::Path;

use regex::Regex;

/// Result of comparing workspace tests against the scenario index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioCheckResult {
    /// Test functions found in source but not listed in the scenario index.
    pub missing_from_index: BTreeSet<String>,
    /// Entries in the scenario index that reference tests not found in source.
    pub stale_in_index: BTreeSet<String>,
}

impl ScenarioCheckResult {
    pub fn is_ok(&self) -> bool {
        self.missing_from_index.is_empty() && self.stale_in_index.is_empty()
    }
}

struct TestPatterns {
    test_fn: Regex,
}

impl TestPatterns {
    fn compile() -> Result<Self, regex::Error> {
        // Matches `#[test] fn name(`, allowing attributes between the
        // attribute and `fn`, a shared line, and `pub`/`pub(...)` tests.
        // Intentional scope: only plain `#[test]` functions with simple
        // `fn name(` signatures are extracted. Async tests (`#[tokio::test]`)
        // and generic test fns do not occur in this workspace; if either is
        // ever added, `check-scenarios` will report the gap loudly instead
        // of silently mis-indexing it.
        Ok(Self {
            test_fn: Regex::new(
                r"#\[test\](?:\s*#\[[^\]]*\])*\s*(?:pub(?:\s*\([^)]*\))?\s+)?fn\s+(\w+)\s*\(",
            )?,
        })
    }

    fn extract(&self, source: &str) -> BTreeSet<String> {
        // Blank string literals, raw strings, and comments first so
        // test-shaped text inside fixtures or documentation is not counted
        // as a real test. Inside `proptest! { ... }` blocks the test fns
        // still carry `#[test]`, so the primary regex above already finds
        // them; no secondary scan is needed (and a bare `fn` scan would
        // false-positive on helpers).
        let source = strip_strings_and_comments(source);
        let mut names = BTreeSet::new();
        for cap in self.test_fn.captures_iter(&source) {
            if let Some(m) = cap.get(1) {
                names.insert(m.as_str().to_string());
            }
        }

        names
    }
}

/// Extract `#[test]` function names from Rust source content.
///
/// Looks for patterns like:
///   `fn some_test_name(`  preceded by `#[test]` (possibly with other attributes in between)
///
/// Also extracts test names from `proptest! { ... #[test] fn name(` blocks.
pub fn extract_test_names(source: &str) -> Result<BTreeSet<String>, regex::Error> {
    Ok(TestPatterns::compile()?.extract(source))
}

/// Blank out string literals, raw strings, and comments so test-shaped
/// text inside fixtures or documentation is not counted as a real test.
/// Newlines are preserved so the cleaned text keeps the source layout.
fn strip_strings_and_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut cleaned: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    let blank = |cleaned: &mut Vec<char>, c: char| {
        cleaned.push(if c == '\n' { '\n' } else { ' ' });
    };
    while i < chars.len() {
        let c = chars[i];
        // Line comment
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                blank(&mut cleaned, chars[i]);
                i += 1;
            }
            continue;
        }
        // Block comment (Rust block comments nest)
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            let mut depth = 1usize;
            blank(&mut cleaned, c);
            blank(&mut cleaned, '*');
            i += 2;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    blank(&mut cleaned, chars[i]);
                    blank(&mut cleaned, '*');
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    blank(&mut cleaned, chars[i]);
                    blank(&mut cleaned, '/');
                    i += 2;
                } else {
                    blank(&mut cleaned, chars[i]);
                    i += 1;
                }
            }
            continue;
        }
        // Byte string b"...", byte raw br#"..."#, C string c"...",
        // and raw C string cr#"..."# all share the same literal shapes.
        // Like the `r` branch below, require a non-identifier predecessor so
        // an identifier that merely ends in `b`/`c` (e.g. `bb"..."`, which
        // lexes as ident plus a normal string) is not misread as a prefixed
        // literal.
        if matches!(c, 'b' | 'c')
            && matches!(chars.get(i + 1), Some('"') | Some('r'))
            && !matches!(cleaned.last(), Some(prev) if prev.is_alphanumeric() || *prev == '_')
        {
            if chars.get(i + 1) == Some(&'"') {
                blank(&mut cleaned, c);
                blank(&mut cleaned, '"');
                i += 2;
                while i < chars.len() {
                    let current = chars[i];
                    blank(&mut cleaned, current);
                    i += 1;
                    if current == '\\' && i < chars.len() {
                        blank(&mut cleaned, chars[i]);
                        i += 1;
                    } else if current == '"' {
                        break;
                    }
                }
                continue;
            }
            let mut hashes = 0usize;
            while chars.get(i + 2 + hashes) == Some(&'#') {
                hashes += 1;
            }
            if chars.get(i + 2 + hashes) == Some(&'"') {
                for _ in 0..hashes + 3 {
                    blank(&mut cleaned, ' ');
                }
                i += 3 + hashes;
                while i < chars.len() {
                    let is_close =
                        chars[i] == '"' && (0..hashes).all(|h| chars.get(i + 1 + h) == Some(&'#'));
                    blank(&mut cleaned, chars[i]);
                    i += 1;
                    if is_close {
                        for _ in 0..hashes {
                            if i < chars.len() {
                                blank(&mut cleaned, chars[i]);
                                i += 1;
                            }
                        }
                        break;
                    }
                }
                continue;
            }
        }
        // Raw string: r, then hashes, then a quote
        if c == 'r' {
            let mut hashes = 0usize;
            while chars.get(i + 1 + hashes) == Some(&'#') {
                hashes += 1;
            }
            if chars.get(i + 1 + hashes) == Some(&'"')
                && !matches!(cleaned.last(), Some(prev) if prev.is_alphanumeric() || *prev == '_')
            {
                // Blank exactly the opener bytes (`r`, hashes, quote) so the
                // cleaned text keeps the source layout.
                for _ in 0..hashes + 2 {
                    blank(&mut cleaned, ' ');
                }
                i += 2 + hashes;
                while i < chars.len() {
                    let is_close =
                        chars[i] == '"' && (0..hashes).all(|h| chars.get(i + 1 + h) == Some(&'#'));
                    blank(&mut cleaned, chars[i]);
                    i += 1;
                    if is_close {
                        for _ in 0..hashes {
                            if i < chars.len() {
                                blank(&mut cleaned, chars[i]);
                                i += 1;
                            }
                        }
                        break;
                    }
                }
                continue;
            }
        }
        // Normal string literal
        if c == '"' {
            blank(&mut cleaned, c);
            i += 1;
            while i < chars.len() {
                let current = chars[i];
                blank(&mut cleaned, current);
                i += 1;
                if current == '\\' && i < chars.len() {
                    blank(&mut cleaned, chars[i]);
                    i += 1;
                } else if current == '"' {
                    break;
                }
            }
            continue;
        }
        // Char literal (but not a lifetime): skip its contents. Escapes are
        // consumed structurally rather than within a fixed source window:
        // `'\''` must not mistake its escaped apostrophe for the closing
        // delimiter, and `'\u{41______}'` (underscores are valid after the
        // hex digits) has no useful length bound. Emitting either literal's
        // chars verbatim can hide a real test or forge a phantom `#[test]`.
        if c == '\'' {
            let close = match chars.get(i + 1).copied() {
                Some('\\') => {
                    let mut j = i + 2;
                    if chars.get(j).copied() == Some('u') && chars.get(j + 1) == Some(&'{') {
                        // Unicode escape: scan to the closing brace.
                        j += 2;
                        while j < chars.len() && chars[j] != '}' {
                            j += 1;
                        }
                        if j < chars.len() {
                            j += 1;
                        }
                    } else if chars.get(j).copied() == Some('x') {
                        // Hex escape: `\x` plus exactly two hex digits.
                        j = (j + 3).min(chars.len());
                    } else if chars.get(j).is_some() {
                        // Short escape: consume exactly one character.
                        j += 1;
                    }
                    (chars.get(j) == Some(&'\'')).then_some(j)
                }
                Some(_) => (chars.get(i + 2) == Some(&'\'')).then_some(i + 2),
                None => None,
            };
            if let Some(end) = close {
                while i <= end {
                    blank(&mut cleaned, chars[i]);
                    i += 1;
                }
                continue;
            }
        }
        cleaned.push(c);
        i += 1;
    }
    cleaned.into_iter().collect()
}

/// Extract scenario names from the scenario index markdown content.
///
/// Looks for backtick-quoted names in the first column of markdown tables:
///   `| \`some_test_name\` | ... |`
pub fn extract_index_entries(index_content: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();

    for line in index_content.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }

        // Split by pipe, get first data cell
        let cells: Vec<&str> = trimmed.split('|').collect();
        if cells.len() < 3 {
            continue;
        }

        let first_cell = cells[1].trim();

        // Skip header rows and separator rows
        if first_cell == "Scenario" || first_cell.chars().all(|c| c == '-' || c == ':' || c == ' ')
        {
            continue;
        }

        // Extract name from backticks: `name`
        if first_cell.starts_with('`') && first_cell.ends_with('`') && first_cell.len() > 2 {
            let name = &first_cell[1..first_cell.len() - 1];
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
    }

    names
}

/// Compare two sets of test names and return the symmetric difference.
///
/// This is the core verification logic, independent of file I/O.
pub fn check_consistency(
    workspace_tests: &BTreeSet<String>,
    index_entries: &BTreeSet<String>,
) -> ScenarioCheckResult {
    let missing_from_index: BTreeSet<String> =
        workspace_tests.difference(index_entries).cloned().collect();

    let stale_in_index: BTreeSet<String> =
        index_entries.difference(workspace_tests).cloned().collect();

    ScenarioCheckResult {
        missing_from_index,
        stale_in_index,
    }
}

/// Scan all Rust source files under a directory for test function names.
pub fn scan_workspace_tests(root: &Path) -> Result<BTreeSet<String>, regex::Error> {
    let patterns = TestPatterns::compile()?;
    let mut all_tests = BTreeSet::new();
    let crates_dir = root.join("crates");

    if !crates_dir.is_dir() {
        return Ok(all_tests);
    }

    scan_dir_recursive(&crates_dir, &mut all_tests, &patterns);
    Ok(all_tests)
}

fn scan_dir_recursive(dir: &Path, tests: &mut BTreeSet<String>, patterns: &TestPatterns) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // Skip target directories and hidden directories
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name.starts_with('.') || name == "snapshots" {
                continue;
            }
            scan_dir_recursive(&path, tests, patterns);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            let names = patterns.extract(&content);
            tests.extend(names);
        }
    }
}

/// Read the scenario index file and extract entries.
pub fn read_scenario_index(root: &Path) -> BTreeSet<String> {
    let index_path = root.join("docs/scenarios/scenario_index.md");
    match std::fs::read_to_string(&index_path) {
        Ok(content) => extract_index_entries(&content),
        Err(_) => BTreeSet::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(source: &str) -> BTreeSet<String> {
        match extract_test_names(source) {
            Ok(names) => names,
            Err(err) => {
                assert!(false, "scanner regex must compile: {err}");
                BTreeSet::new()
            }
        }
    }

    #[test]
    fn escaped_apostrophe_literal_does_not_hide_later_tests() {
        // The escaped apostrophe used to be accepted as the closing
        // delimiter, leaving the real one to start a phantom literal that
        // blanked the rest of the file.
        let source = r#"
macro_rules! discard { ($($t:tt)*) => {}; }
discard! { '\'' '"' }
#[test]
fn real_test() {}
"#;
        assert!(names(source).contains("real_test"));
    }

    #[test]
    fn unicode_escape_underscores_do_not_hide_later_tests() {
        // Underscores are valid after the hex digits, so the literal is
        // longer than any fixed scan window.
        let source = r#"
macro_rules! discard { ($($t:tt)*) => {}; }
discard! { '\u{41______}' '"' }
#[test]
fn real_test() {}
"#;
        assert!(names(source).contains("real_test"));
    }

    #[test]
    fn hex_escape_literals_do_not_hide_later_tests() {
        // `\x27` is an apostrophe, so stopping at the first post-backslash
        // character would expose its closing quote as a new opener.
        let source = r#"
macro_rules! discard { ($($t:tt)*) => {}; }
discard! { '\x41' '\x27' '"' }
#[test]
fn real_test() {}
"#;
        assert!(names(source).contains("real_test"));
    }

    #[test]
    fn lifetimes_are_not_mistaken_for_char_literals() {
        let source = r#"
fn borrow<'a>(value: &'a str) -> &'a str { value }
#[test]
fn real_test() {}
"#;
        let found = names(source);
        assert!(found.contains("real_test"));
        assert_eq!(found.len(), 1);
    }
}
