use unicode_normalization::UnicodeNormalization;

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Compute normalized directory collision key (`name_key`) per TDD v2.5 §3.2 & §10.
/// Applies Unicode NFC normalization, trims trailing spaces/dots, and case-folds.
pub fn normalize_name_key(name: &str) -> String {
    let nfc: String = name.nfc().collect();
    let trimmed = nfc.trim_end_matches([' ', '.']);
    let effective = if trimmed.is_empty() { nfc.as_str() } else { trimmed };
    effective.to_lowercase()
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    if let Some(idx) = name.rfind('.') {
        if idx > 0 && idx + 1 < name.len() {
            return (&name[..idx], &name[idx..]);
        }
    }
    (name, "")
}

/// Sanitize a display name for safe filesystem projection while preserving extension.
pub fn sanitize_filename(name: &str, max_bytes: usize) -> String {
    let nfc: String = name.nfc().collect();
    let mut cleaned = String::with_capacity(nfc.len());
    for ch in nfc.chars() {
        if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    let base = if trimmed.is_empty() {
        "untitled".to_string()
    } else {
        trimmed
    };

    let (stem, ext) = split_stem_ext(&base);
    let first_label = base.split('.').next().unwrap_or(stem);
    let upper_first = first_label.to_ascii_uppercase();
    let safe_stem = if RESERVED_WINDOWS_NAMES.contains(&upper_first.as_str()) {
        format!("_{}", stem)
    } else {
        stem.to_string()
    };

    let limit = max_bytes.max(16);
    if safe_stem.len() + ext.len() <= limit {
        return format!("{}{}", safe_stem, ext);
    }

    if ext.len() + 1 >= limit {
        let mut cut = 0usize;
        for ch in format!("{}{}", safe_stem, ext).chars() {
            if cut + ch.len_utf8() > limit {
                break;
            }
            cut += ch.len_utf8();
        }
        let full = format!("{}{}", safe_stem, ext);
        return full[..cut].to_string();
    }

    let allowed_stem = limit - ext.len();
    let mut cut = 0usize;
    for ch in safe_stem.chars() {
        if cut + ch.len_utf8() > allowed_stem {
            break;
        }
        cut += ch.len_utf8();
    }
    format!("{}{}", &safe_stem[..cut], ext)
}

/// Disambiguate colliding filename using stable short ID suffix: `name~7af2.pdf` (§3.2).
/// `id_len` increases on secondary collision.
pub fn disambiguate_filename(name: &str, stable_id: &str, id_len: usize, max_bytes: usize) -> String {
    let sanitized = sanitize_filename(name, max_bytes);
    let (stem, ext) = split_stem_ext(&sanitized);
    let short_id: String = stable_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(id_len.clamp(4, 32))
        .collect::<String>()
        .to_lowercase();
    let suffix = format!("~{}", short_id);
    let limit = max_bytes.max(suffix.len() + ext.len() + 1);
    let max_stem = limit.saturating_sub(suffix.len() + ext.len());
    let mut cut = 0usize;
    for ch in stem.chars() {
        if cut + ch.len_utf8() > max_stem {
            break;
        }
        cut += ch.len_utf8();
    }
    format!("{}{}{}", &stem[..cut], suffix, ext)
}

/// Generate CJK/Unicode character bigrams for dictionary-free FTS5 search (§12.2).
/// Handles repeated chars (叠词) and field boundaries cleanly.
pub fn chinese_bigrams(text: &str) -> String {
    let mut tokens = Vec::new();
    let mut cjk_buf: Vec<char> = Vec::new();
    let flush = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        if buf.len() == 1 {
            out.push(buf[0].to_string());
        } else {
            for win in buf.windows(2) {
                let mut s = String::with_capacity(8);
                s.push(win[0]);
                s.push(win[1]);
                out.push(s);
            }
        }
        buf.clear();
    };

    for ch in text.nfc() {
        if is_cjk(ch) {
            cjk_buf.push(ch);
        } else {
            flush(&mut cjk_buf, &mut tokens);
        }
    }
    flush(&mut cjk_buf, &mut tokens);
    tokens.join(" ")
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}
