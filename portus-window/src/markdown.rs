//! Minimal, strictly HTML-escaped GFM-subset Markdown renderer for sandboxed
//! local document presentation in Portus Window (zero external dependencies,
//! zero raw HTML passthrough, zero JavaScript).

pub fn render_markdown_document(title: &str, markdown: &str) -> String {
    let escaped_title = escape_html(title);
    let body = render_markdown_body(markdown);
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{escaped_title}</title><style>
:root{{color-scheme:dark}}
html,body{{margin:0;padding:0;background:#0d1117;color:#e6edf3;font:15px/1.65 system-ui,-apple-system,Segoe UI,Roboto,sans-serif}}
main{{max-width:900px;margin:0 auto;padding:32px 28px 56px}}
h1,h2,h3,h4,h5,h6{{margin:1.4em 0 .6em;line-height:1.25;font-weight:650;color:#f0f6fc}}
h1{{font-size:1.9em;padding-bottom:.3em;border-bottom:1px solid #30363d}}
h2{{font-size:1.45em;padding-bottom:.25em;border-bottom:1px solid #21262d}}
h3{{font-size:1.2em}}
p{{margin:.75em 0}}
ul,ol{{margin:.6em 0;padding-left:1.6em}}
li{{margin:.25em 0}}
blockquote{{margin:1em 0;padding:.4em 1em;border-left:3px solid #388bfd;background:#161b22;color:#b1bac4;border-radius:0 6px 6px 0}}
hr{{border:0;border-top:1px solid #30363d;margin:1.5em 0}}
code{{font:13px/1.5 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;background:#161b22;padding:.15em .4em;border-radius:5px;border:1px solid #30363d}}
pre{{background:#161b22;border:1px solid #30363d;border-radius:8px;padding:14px 16px;overflow-x:auto;margin:1em 0}}
pre code{{background:none;border:0;padding:0;font-size:13px;line-height:1.55}}
table{{border-collapse:collapse;width:100%;margin:1em 0;font-size:14px}}
th,td{{border:1px solid #30363d;padding:8px 12px;text-align:left;vertical-align:top}}
th{{background:#161b22;color:#f0f6fc;font-weight:600}}
tr:nth-child(even) td{{background:rgba(255,255,255,.02)}}
.md-link{{color:#58a6ff;text-decoration:underline}}
.md-link-url{{color:#8b949e;font-size:.88em}}
</style></head><body><main>{body}</main></body></html>"#
    )
}

fn render_markdown_body(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut out = String::with_capacity(markdown.len() + 256);
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ~~~)
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence = if trimmed.starts_with("```") {
                "```"
            } else {
                "~~~"
            };
            i += 1;
            let mut code = String::new();
            while i < lines.len() && !lines[i].trim().starts_with(fence) {
                code.push_str(&escape_html(lines[i]));
                code.push('\n');
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            out.push_str("<pre><code>");
            out.push_str(&code);
            out.push_str("</code></pre>\n");
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }

        // ATX Heading
        if let Some((level, heading_text)) = parse_heading(trimmed) {
            out.push_str(&format!(
                "<h{level}>{}</h{level}>\n",
                render_inline(heading_text)
            ));
            i += 1;
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                let content = lines[i].trim().strip_prefix('>').unwrap_or("").trim_start();
                quote_lines.push(render_inline(content));
                i += 1;
            }
            out.push_str("<blockquote><p>");
            out.push_str(&quote_lines.join("<br>"));
            out.push_str("</p></blockquote>\n");
            continue;
        }

        // GFM Table
        if i + 1 < lines.len() && is_table_separator(lines[i + 1]) && line.contains('|') {
            let headers = split_table_row(line);
            i += 2;
            out.push_str("<table><thead><tr>");
            for cell in headers {
                out.push_str("<th>");
                out.push_str(&render_inline(cell));
                out.push_str("</th>");
            }
            out.push_str("</tr></thead><tbody>");
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                out.push_str("<tr>");
                for cell in split_table_row(lines[i]) {
                    out.push_str("<td>");
                    out.push_str(&render_inline(cell));
                    out.push_str("</td>");
                }
                out.push_str("</tr>");
                i += 1;
            }
            out.push_str("</tbody></table>\n");
            continue;
        }

        // Unordered list
        if is_unordered_item(trimmed).is_some() {
            out.push_str("<ul>\n");
            while i < lines.len() {
                let Some(item) = is_unordered_item(lines[i].trim()) else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ul>\n");
            continue;
        }

        // Ordered list
        if is_ordered_item(trimmed).is_some() {
            out.push_str("<ol>\n");
            while i < lines.len() {
                let Some(item) = is_ordered_item(lines[i].trim()) else {
                    break;
                };
                out.push_str("<li>");
                out.push_str(&render_inline(item));
                out.push_str("</li>\n");
                i += 1;
            }
            out.push_str("</ol>\n");
            continue;
        }

        // Paragraph
        let mut para = Vec::new();
        while i < lines.len() {
            let cur = lines[i].trim();
            if cur.is_empty()
                || cur.starts_with("```")
                || cur.starts_with("~~~")
                || cur.starts_with('>')
                || is_horizontal_rule(cur)
                || parse_heading(cur).is_some()
                || is_unordered_item(cur).is_some()
                || is_ordered_item(cur).is_some()
            {
                break;
            }
            para.push(render_inline(cur));
            i += 1;
        }
        out.push_str("<p>");
        out.push_str(&para.join(" "));
        out.push_str("</p>\n");
    }

    out
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.starts_with(' ') || rest.is_empty() {
        Some((hashes, rest.trim()))
    } else {
        None
    }
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    chars.len() >= 3 && (chars.iter().all(|c| *c == '-') || chars.iter().all(|c| *c == '*'))
}

fn is_unordered_item(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
}

fn is_ordered_item(trimmed: &str) -> Option<&str> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    trimmed[digits..].strip_prefix(". ")
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_table_row(line: &str) -> Vec<&str> {
    let trimmed = line.trim().trim_matches('|');
    trimmed.split('|').map(str::trim).collect()
}

fn render_inline(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    let mut i = 0;

    while i < chars.len() {
        // Inline code: `...`
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|c| *c == '`') {
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                out.push_str("<code>");
                out.push_str(&escape_html(&code));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }

        // Bold: **...**
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = find_double(&chars, i + 2, '*') {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str("<strong>");
                out.push_str(&render_inline(&inner));
                out.push_str("</strong>");
                i = end + 2;
                continue;
            }
        }

        // Italic: *...*
        if chars[i] == '*' {
            if let Some(end) = chars[i + 1..].iter().position(|c| *c == '*') {
                if end > 0 {
                    let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                    out.push_str("<em>");
                    out.push_str(&render_inline(&inner));
                    out.push_str("</em>");
                    i += end + 2;
                    continue;
                }
            }
        }

        // Safe non-navigating link display: [label](url)
        if chars[i] == '[' {
            if let Some((label, url, next_idx)) = parse_link(&chars, i) {
                out.push_str("<span class=\"md-link\">");
                out.push_str(&escape_html(&label));
                out.push_str("</span>");
                if !url.is_empty() {
                    out.push_str(" <span class=\"md-link-url\">(");
                    out.push_str(&escape_html(&url));
                    out.push_str(")</span>");
                }
                i = next_idx;
                continue;
            }
        }

        match chars[i] {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
        i += 1;
    }

    out
}

fn find_double(chars: &[char], start: usize, target: char) -> Option<usize> {
    let mut j = start;
    while j + 1 < chars.len() {
        if chars[j] == target && chars[j + 1] == target {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let close_bracket = chars[start + 1..].iter().position(|c| *c == ']')? + start + 1;
    if close_bracket + 1 >= chars.len() || chars[close_bracket + 1] != '(' {
        return None;
    }
    let close_paren =
        chars[close_bracket + 2..].iter().position(|c| *c == ')')? + close_bracket + 2;
    let label: String = chars[start + 1..close_bracket].iter().collect();
    let url: String = chars[close_bracket + 2..close_paren].iter().collect();
    Some((label, url, close_paren + 1))
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_renderer_escapes_html_and_renders_core_gfm_blocks() {
        let md = "# Report <script>alert(1)</script>\n\n**Bold** and `code` and [link](javascript:alert(1)).\n\n| Col A | Col B |\n| --- | --- |\n| 1 | 2 |\n";
        let html = render_markdown_document("notes.md", md);
        assert!(html.contains("<h1>Report &lt;script&gt;alert(1)&lt;/script&gt;</h1>"));
        assert!(html.contains("<strong>Bold</strong>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("<table><thead><tr><th>Col A</th><th>Col B</th></tr></thead>"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("href=\"javascript:"));
    }
}
