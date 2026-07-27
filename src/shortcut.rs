//! The Super+Shift+S entry in COSMIC's custom shortcuts.
//!
//! This edits **another application's config**, so getting it wrong breaks
//! every shortcut the user has. It does not deserialize — mirroring COSMIC's
//! types would rewrite the file lossily when they change. It splits the RON
//! map into top-level entries and re-emits the ones it did not write verbatim.
//! The scanner tracks nesting *and* strings, so a `}` inside a `Spawn("…")`
//! is not mistaken for structure (the old `rfind('}')` got that wrong).

use std::path::PathBuf;

/// The command our entry runs. Also how we recognise our own entry later.
const STOP_COMMAND: &str = "cosmic-recorder --stop";

/// Stored without its leading indent, like every entry `split_entries`
/// produces; [`render`] puts it back.
const ENTRY: &str = "\
(
        modifiers: [
            Super,
            Shift,
        ],
        key: \"s\",
        description: Some(\"Stop Cosmic Recorder\"),
    ): Spawn(\"cosmic-recorder --stop\"),";

/// The indent `cosmic-settings` uses for top-level entries.
const INDENT: &str = "    ";

fn config_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?.join("cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom"),
    )
}

/// `None` when the boundaries are not certain — an uncertain parse must never
/// lead to a rewrite.
fn split_entries(body: &str) -> Option<Vec<String>> {
    let mut entries = Vec::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0usize;

    for (i, c) in body.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                // More closers than openers: we have lost the structure.
                if depth < 0 {
                    return None;
                }
            }
            // Only a comma at depth 0 ends an entry.
            ',' if depth == 0 => {
                let entry = body[start..=i].trim();
                if !entry.is_empty() {
                    entries.push(entry.to_owned());
                }
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }

    if depth != 0 || in_string {
        return None;
    }
    // A trailing entry without its comma means the file is not in the
    // comma-terminated form cosmic-settings writes. Don't guess.
    if !body[start..].trim().is_empty() {
        return None;
    }
    Some(entries)
}

/// Split a whole `{ … }` map file into its entries.
fn parse(contents: &str) -> Option<Vec<String>> {
    let trimmed = contents.trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    split_entries(inner)
}

/// Round-trips byte-for-byte against a file cosmic-settings wrote.
fn render(entries: &[String]) -> String {
    if entries.is_empty() {
        return String::from("{\n}\n");
    }
    let mut out = String::from("{\n");
    for entry in entries {
        out.push_str(INDENT);
        // Entries are stored with their trailing comma already attached.
        out.push_str(entry);
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

fn is_ours(entry: &str) -> bool {
    entry.contains(STOP_COMMAND)
}

/// Returns whether the shortcut is present afterwards; `false` only changes
/// which hint the countdown card shows.
pub fn ensure() -> bool {
    let Some(path) = config_path() else {
        return false;
    };
    // A missing file is normal: the user has never set a custom shortcut.
    let contents = std::fs::read_to_string(&path).unwrap_or_else(|_| String::from("{\n}"));

    let Some(mut entries) = parse(&contents) else {
        // Not a shape we can edit without risking the user's other shortcuts.
        return false;
    };
    if entries.iter().any(|e| is_ours(e)) {
        return true;
    }
    entries.push(String::from(ENTRY));

    let Some(parent) = path.parent() else {
        return false;
    };
    std::fs::create_dir_all(parent).is_ok() && std::fs::write(&path, render(&entries)).is_ok()
}

/// Leaves every other shortcut untouched.
pub fn remove() -> Result<bool, String> {
    let Some(path) = config_path() else {
        return Err(String::from("no config directory"));
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        // Nothing to remove.
        return Ok(false);
    };
    let Some(entries) = parse(&contents) else {
        return Err(format!(
            "{} is not in a shape this can edit safely — remove the \
             \"Stop Cosmic Recorder\" shortcut in COSMIC Settings instead",
            path.display()
        ));
    };
    let kept: Vec<String> = entries.iter().filter(|e| !is_ours(e)).cloned().collect();
    if kept.len() == entries.len() {
        return Ok(false);
    }
    std::fs::write(&path, render(&kept)).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_FILE: &str = "\
{
    (
        modifiers: [
            Super,
        ],
    ): System(AppLibrary),
    (
        modifiers: [
            Super,
        ],
        key: \"v\",
        description: Some(\"Toggle ClippyLand\"),
    ): Spawn(\"cosmic-applet-clippy-land --toggle\"),
}
";

    #[test]
    fn splits_a_real_cosmic_file() {
        let entries = parse(REAL_FILE).expect("well-formed");
        assert_eq!(entries.len(), 2);
        assert!(entries[0].contains("System(AppLibrary)"));
        assert!(entries[1].contains("clippy-land"));
    }

    #[test]
    fn empty_map_parses() {
        assert_eq!(parse("{\n}").unwrap().len(), 0);
        assert_eq!(parse("{}").unwrap().len(), 0);
    }

    /// The old `rfind('}')` bug: a brace inside a string read as structure.
    #[test]
    fn braces_and_commas_inside_strings_are_not_structure() {
        let file = "{\n    (key: \"x\"): Spawn(\"sh -c 'if x; then y; fi } , '\"),\n}";
        let entries = parse(file).expect("well-formed");
        assert_eq!(entries.len(), 1, "the string content must not split it");
        assert!(entries[0].contains("fi }"));
    }

    #[test]
    fn refuses_anything_it_cannot_be_sure_about() {
        // Unbalanced.
        assert!(parse("{\n    (a: [1,): X,\n}").is_none());
        // Not a map.
        assert!(parse("[1, 2]").is_none());
        // Last entry has no trailing comma — not the shape cosmic-settings
        // writes, so appending could produce invalid RON.
        assert!(parse("{\n    (key: \"x\"): Spawn(\"y\")\n}").is_none());
        // Unterminated string.
        assert!(parse("{\n    (key: \"x): Spawn(\"y\"),\n}").is_none());
    }

    /// Reading someone else's file and writing it back must not change a byte.
    #[test]
    fn round_trip_is_byte_identical() {
        let entries = parse(REAL_FILE).unwrap();
        assert_eq!(render(&entries), REAL_FILE);
    }

    #[test]
    fn adding_then_removing_restores_the_original_entries() {
        let original = parse(REAL_FILE).unwrap();

        let mut with_ours = original.clone();
        with_ours.push(String::from(ENTRY));
        let rendered = render(&with_ours);

        // Our entry survives a round trip and is recognisable.
        let reparsed = parse(&rendered).unwrap();
        assert_eq!(reparsed.len(), 3);
        assert_eq!(reparsed.iter().filter(|e| is_ours(e)).count(), 1);

        // Removing it leaves the user's own shortcuts exactly as they were.
        let kept: Vec<String> = reparsed.into_iter().filter(|e| !is_ours(e)).collect();
        assert_eq!(kept, original);
    }

    #[test]
    fn our_entry_is_itself_well_formed() {
        let file = render(&[String::from(ENTRY)]);
        let entries = parse(&file).expect("the entry we write must parse back");
        assert_eq!(entries.len(), 1);
        assert!(is_ours(&entries[0]));
    }
}
