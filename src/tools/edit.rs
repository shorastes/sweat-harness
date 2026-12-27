use std::fs;
use std::path::Path;

/// Normalizes smart quotes, typographic dashes, and exotic spaces for fuzzy line matching
/// (clean-room specification from OpenCode's EditTool behavior).
fn normalize_for_match(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

fn dominant_line_ending(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count().saturating_sub(crlf);
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

/// Aligns `after` lines against `before` lines via Longest Common Subsequence
/// so unchanged/modified lines keep their original CRLF/LF line endings in mixed files.
fn align_lines(before: &[String], after: &[String]) -> Vec<Option<usize>> {
    let rows = before.len() + 1;
    let cols = after.len() + 1;
    let mut dp = vec![0u32; rows * cols];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            dp[i * cols + j] = if before[i] == after[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut result = vec![None; after.len()];
    let (mut i, mut j) = (0usize, 0usize);
    let mut gap_before = Vec::new();
    let mut gap_after = Vec::new();

    let flush = |res: &mut Vec<Option<usize>>, gb: &mut Vec<usize>, ga: &mut Vec<usize>| {
        for (k, &aj) in ga.iter().enumerate() {
            res[aj] = gb.get(k).copied();
        }
        gb.clear();
        ga.clear();
    };

    while i < before.len() && j < after.len() {
        if before[i] == after[j] {
            flush(&mut result, &mut gap_before, &mut gap_after);
            result[j] = Some(i);
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            gap_before.push(i);
            i += 1;
        } else {
            gap_after.push(j);
            j += 1;
        }
    }
    while i < before.len() {
        gap_before.push(i);
        i += 1;
    }
    while j < after.len() {
        gap_after.push(j);
        j += 1;
    }
    flush(&mut result, &mut gap_before, &mut gap_after);
    result
}

fn with_region_endings(region: &str, replacement: &str, fallback: &str) -> String {
    if !replacement.contains('\n') {
        return replacement.to_string();
    }
    if !region.contains('\n') {
        return if fallback == "\n" {
            replacement.to_string()
        } else {
            replacement.replace('\n', fallback)
        };
    }

    let mut before_lines = Vec::new();
    let mut endings = Vec::new();
    let bytes = region.as_bytes();
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            if idx > start && bytes[idx - 1] == b'\r' {
                before_lines.push(normalize_for_match(region[start..idx - 1].trim_end()));
                endings.push("\r\n");
            } else {
                before_lines.push(normalize_for_match(region[start..idx].trim_end()));
                endings.push("\n");
            }
            start = idx + 1;
        }
        idx += 1;
    }
    if start < region.len() {
        before_lines.push(normalize_for_match(region[start..].trim_end()));
    }

    let after_raw: Vec<&str> = replacement.split('\n').collect();
    let after_keys: Vec<String> = after_raw
        .iter()
        .map(|l| normalize_for_match(l.trim_end()))
        .collect();
    let aligned = align_lines(&before_lines, &after_keys);

    let mut out = String::with_capacity(replacement.len() + 16);
    for (k, line) in after_raw.iter().enumerate() {
        out.push_str(line);
        if k + 1 < after_raw.len() {
            let eol = aligned[k]
                .and_then(|src_idx| endings.get(src_idx).copied())
                .unwrap_or(fallback);
            out.push_str(eol);
        }
    }
    out
}

/// Maps an LF-normalized match range back to byte offsets in the original source string.
fn map_lf_span_to_original(original: &str, lf_start: usize, lf_end: usize) -> (usize, usize) {
    let bytes = original.as_bytes();
    let mut lf_pos = 0usize;
    let mut orig_start = 0usize;
    let mut orig_end = bytes.len();
    let mut found_start = false;

    let mut i = 0usize;
    while i < bytes.len() {
        if !found_start && lf_pos == lf_start {
            orig_start = i;
            found_start = true;
        }
        if lf_pos == lf_end {
            orig_end = i;
            break;
        }
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            i += 2;
            lf_pos += 1;
        } else {
            i += 1;
            lf_pos += 1;
        }
    }
    if !found_start {
        orig_start = bytes.len();
    }
    (orig_start, orig_end)
}

#[derive(Debug)]
pub struct EditOutcome {
    pub replacements: usize,
    pub bytes_written: usize,
}

/// Applies an exact replacement preserving CRLF/LF endings and guarding against ambiguous matches.
pub fn apply_exact_edit(
    path: &Path,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<EditOutcome, String> {
    if old_string == new_string {
        return Err("new_string must differ from old_string".into());
    }
    let original = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let fallback_eol = dominant_line_ending(&original);

    let lf_content = original.replace("\r\n", "\n");
    let lf_old = old_string.replace("\r\n", "\n");
    let lf_new = new_string.replace("\r\n", "\n");

    let mut matches: Vec<(usize, usize)> = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = lf_content[offset..].find(&lf_old) {
        let s = offset + pos;
        let e = s + lf_old.len();
        matches.push((s, e));
        offset = e;
        if lf_old.is_empty() {
            break;
        }
    }

    if matches.is_empty() {
        return Err(format!(
            "old_string not found in {} (ensure exact indentation and surrounding context)",
            path.display()
        ));
    }
    if !replace_all && matches.len() > 1 {
        return Err(format!(
            "old_string matched {} times in {}; provide more context or set replace_all=true",
            matches.len(),
            path.display()
        ));
    }

    let orig_spans: Vec<(usize, usize)> = matches
        .iter()
        .map(|&(s, e)| map_lf_span_to_original(&original, s, e))
        .collect();

    let mut rebuilt = String::with_capacity(original.len());
    let mut cursor = 0usize;
    for (os, oe) in &orig_spans {
        rebuilt.push_str(&original[cursor..*os]);
        let region = &original[*os..*oe];
        let adjusted = with_region_endings(region, &lf_new, fallback_eol);
        rebuilt.push_str(&adjusted);
        cursor = *oe;
    }
    rebuilt.push_str(&original[cursor..]);

    fs::write(path, &rebuilt).map_err(|e| format!("failed to write {}: {}", path.display(), e))?;
    Ok(EditOutcome {
        replacements: orig_spans.len(),
        bytes_written: rebuilt.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::new_id;

    #[test]
    fn preserves_crlf_endings_on_windows_files() {
        let p = std::env::temp_dir().join(format!("{}.txt", new_id("edit_crlf")));
        fs::write(&p, "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        let outcome = apply_exact_edit(&p, "beta\ngamma", "BETA\nGAMMA", false).unwrap();
        assert_eq!(outcome.replacements, 1);
        let after = fs::read_to_string(&p).unwrap();
        assert_eq!(after, "alpha\r\nBETA\r\nGAMMA\r\n");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn rejects_ambiguous_single_edit() {
        let p = std::env::temp_dir().join(format!("{}.txt", new_id("edit_amb")));
        fs::write(&p, "foo\nbar\nfoo\n").unwrap();
        let err = apply_exact_edit(&p, "foo", "baz", false).unwrap_err();
        assert!(err.contains("matched 2 times"));
        let _ = fs::remove_file(&p);
    }
}
