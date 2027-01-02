//! Pure-Rust document text extraction for FTS5 indexing and invoice heuristics.

use serde::{Deserialize, Serialize};

const MAX_EXTRACTED_CHARS: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentExtract {
    pub text: String,
    pub looks_like_invoice: bool,
}

pub fn extract_document_text(ext: &str, bytes: &[u8]) -> Option<DocumentExtract> {
    let raw = match ext {
        "txt" | "md" | "json" | "csv" | "tsv" | "xml" | "log" | "yaml" | "yml" | "toml" | "rs"
        | "ts" | "tsx" | "js" | "kt" | "swift" | "py" | "sql" => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        "html" | "htm" => strip_html_tags(&String::from_utf8_lossy(bytes)),
        "pdf" if bytes.starts_with(b"%PDF-") => extract_pdf_ascii_literals(bytes),
        _ => return None,
    };
    let mut text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.len() > MAX_EXTRACTED_CHARS {
        let mut cut = MAX_EXTRACTED_CHARS;
        while !text.is_char_boundary(cut) && cut > 0 {
            cut -= 1;
        }
        text.truncate(cut);
    }
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let looks_like_invoice = lower.contains("invoice")
        || lower.contains("receipt")
        || text.contains("发票")
        || text.contains("报销")
        || text.contains("收据");
    Some(DocumentExtract {
        text,
        looks_like_invoice,
    })
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Lightweight fallback extraction for uncompressed PDF literal text strings `(Hello) Tj`.
fn extract_pdf_ascii_literals(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < MAX_EXTRACTED_CHARS {
        if bytes[i] == b'(' {
            i += 1;
            let mut cur = String::new();
            let mut esc = false;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if esc {
                    if b.is_ascii_graphic() || b == b' ' {
                        cur.push(b as char);
                    }
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b')' {
                    break;
                } else if (0x20..=0x7E).contains(&b) {
                    cur.push(b as char);
                }
            }
            let trimmed = cur.trim();
            if trimmed.len() >= 2 {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(trimmed);
            }
        } else {
            i += 1;
        }
    }
    out
}
