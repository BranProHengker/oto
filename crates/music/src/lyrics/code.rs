use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Target programming language for code-style lyrics rewriting and syntax tokenization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CodeDialect {
    #[default]
    TypeScript,
    Rust,
}

impl CodeDialect {
    pub const ALL: [Self; 2] = [Self::TypeScript, Self::Rust];

    pub fn id(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Rust => "rust",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::TypeScript => "settings-code-dialect-ts",
            Self::Rust => "settings-code-dialect-rust",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::TypeScript => "ts",
            Self::Rust => "rs",
        }
    }
}

/// Visual contrast tier for a rendered code token so sung lyrics lead the eye.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenRole {
    /// Primary sung words and identifiers (tier 1: full contrast + active glow).
    Lyric,
    /// Quoted lyric phrases inside strings (tier 1: warm highlight).
    StringLiteral,
    /// Language scaffolding such as `let`, `match`, `return`, `const` (tier 2: muted tint).
    Keyword,
    /// Backing vocals or inline comments `// ...` (tier 2: muted italic).
    Comment,
    /// Punctuation and operators `&`, `::`, `=>`, `{`, `}`, `(`, `)`, `;` (tier 3: dimmed).
    Symbol,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeToken {
    pub role: TokenRole,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeLine {
    pub tokens: Vec<CodeToken>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeOrigin {
    RuleBased,
    Ai,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeSheet {
    pub dialect: CodeDialect,
    pub origin: CodeOrigin,
    pub lines: Vec<CodeLine>,
}

/// Stable 64-bit FNV-1a digest of source lines so cache entries invalidate on lyrics edits.
pub fn fingerprint(lines: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for line in lines {
        for byte in line.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Offline 0 ms heuristic rewriter mapping lyric lines 1:1 to `.ts` or `.rs` code expressions
/// while keeping sung words in natural left-to-right order without repeating variables.
pub fn rewrite_heuristic(lines: &[&str], backing: &[bool], dialect: CodeDialect) -> CodeSheet {
    let rewritten = lines
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let is_backing = backing.get(index).copied().unwrap_or(false);
            let formatted = format_line_varied(raw, is_backing, dialect, index);
            let comment = formatted.trim_start().starts_with("//");
            tokenize_line(&formatted, dialect, comment)
        })
        .collect();

    CodeSheet {
        dialect,
        origin: CodeOrigin::RuleBased,
        lines: rewritten,
    }
}

/// Tokenizes already-rewritten code lines (from AI or rules) into 3-tier `CodeLine`s.
pub fn tokenize_lines(lines: &[String], dialect: CodeDialect, backing: &[bool]) -> Vec<CodeLine> {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let trimmed = line.trim();
            let comment = backing.get(index).copied().unwrap_or(false) && trimmed.starts_with("//");
            tokenize_line(trimmed, dialect, comment)
        })
        .collect()
}

/// Classifies keywords, strings, comments, symbols, and lyric identifiers cleanly on UTF-8 boundaries.
pub fn tokenize_line(code: &str, dialect: CodeDialect, force_comment: bool) -> CodeLine {
    if code.trim().is_empty() {
        return CodeLine {
            tokens: Vec::new(),
            text: String::new(),
        };
    }
    if force_comment || code.trim_start().starts_with("//") {
        let trimmed = code.trim_start();
        let owned = if trimmed.starts_with("//") {
            code.to_owned()
        } else {
            format!("// {trimmed}")
        };
        return CodeLine {
            tokens: vec![CodeToken {
                role: TokenRole::Comment,
                text: owned.clone(),
            }],
            text: owned,
        };
    }

    let mut tokens: Vec<CodeToken> = Vec::new();
    let bytes = code.as_bytes();
    let mut index = 0;

    while index < code.len() {
        let rest = &code[index..];
        let Some(ch) = rest.chars().next() else {
            break;
        };

        if ch.is_whitespace() {
            let end = rest
                .char_indices()
                .find(|(_, next)| !next.is_whitespace())
                .map_or(rest.len(), |(offset, _)| offset);
            push_token(&mut tokens, TokenRole::Symbol, &rest[..end]);
            index += end;
            continue;
        }

        if rest.starts_with("//") {
            push_token(&mut tokens, TokenRole::Comment, rest);
            break;
        }

        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let mut cursor = quote.len_utf8();
            let mut escaped = false;
            while cursor < rest.len() {
                let Some(next) = rest[cursor..].chars().next() else {
                    break;
                };
                cursor += next.len_utf8();
                if escaped {
                    escaped = false;
                } else if next == '\\' {
                    escaped = true;
                } else if next == quote {
                    break;
                }
            }
            push_token(&mut tokens, TokenRole::StringLiteral, &rest[..cursor]);
            index += cursor;
            continue;
        }

        if is_symbol(ch) {
            let next_two = rest.get(..2);
            let width = match next_two {
                Some("::" | "=>" | "->" | "??" | "==" | "!=" | "<=" | ">=" | "&&" | "||") => 2,
                _ => ch.len_utf8(),
            };
            push_token(&mut tokens, TokenRole::Symbol, &rest[..width]);
            index += width;
            continue;
        }

        let end = rest
            .char_indices()
            .find(|(_, next)| {
                next.is_whitespace()
                    || is_symbol(*next)
                    || *next == '"'
                    || *next == '\''
                    || *next == '`'
            })
            .map_or(rest.len(), |(offset, _)| offset);
        let word = &rest[..end];
        let role = if is_keyword(word, dialect) {
            TokenRole::Keyword
        } else {
            TokenRole::Lyric
        };
        push_token(&mut tokens, role, word);
        index += end;
        if index > bytes.len() {
            break;
        }
    }

    CodeLine {
        tokens,
        text: code.to_owned(),
    }
}

fn push_token(tokens: &mut Vec<CodeToken>, role: TokenRole, slice: &str) {
    if slice.is_empty() {
        return;
    }
    if let Some(last) = tokens.last_mut()
        && last.role == role
    {
        last.text.push_str(slice);
        return;
    }
    tokens.push(CodeToken {
        role,
        text: slice.to_owned(),
    });
}

fn is_symbol(ch: char) -> bool {
    matches!(
        ch,
        '(' | ')'
            | '{'
            | '}'
            | '['
            | ']'
            | ';'
            | ':'
            | ','
            | '.'
            | '='
            | '>'
            | '<'
            | '&'
            | '*'
            | '+'
            | '-'
            | '/'
            | '|'
            | '?'
            | '!'
            | '@'
            | '#'
    )
}

fn is_keyword(word: &str, dialect: CodeDialect) -> bool {
    match dialect {
        CodeDialect::TypeScript => matches!(
            word,
            "async"
                | "function"
                | "const"
                | "let"
                | "var"
                | "return"
                | "await"
                | "if"
                | "else"
                | "switch"
                | "case"
                | "default"
                | "for"
                | "while"
                | "throw"
                | "try"
                | "catch"
                | "finally"
                | "new"
                | "null"
                | "undefined"
                | "true"
                | "false"
                | "export"
                | "import"
                | "type"
                | "interface"
                | "typeof"
                | "void"
        ),
        CodeDialect::Rust => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "const"
                | "pub"
                | "async"
                | "await"
                | "match"
                | "if"
                | "else"
                | "return"
                | "loop"
                | "while"
                | "for"
                | "in"
                | "impl"
                | "struct"
                | "enum"
                | "trait"
                | "use"
                | "mod"
                | "self"
                | "Self"
                | "true"
                | "false"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
                | "Option"
                | "Result"
                | "Box"
                | "Vec"
                | "unreachable"
        ),
    }
}

pub fn format_line_varied(raw: &str, backing: bool, dialect: CodeDialect, index: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let paren_wrapped = trimmed.starts_with('(') && trimmed.ends_with(')') && trimmed.len() > 2;
    if backing || paren_wrapped {
        let inner = trimmed.trim_start_matches('(').trim_end_matches(')').trim();
        return format!("// {inner}");
    }

    let is_question = trimmed.ends_with('?');
    let is_exclaim = trimmed.ends_with('!');
    let is_negation = has_negation(trimmed);
    let clean = trimmed.trim_end_matches(['?', '!', '.', ',']).trim();
    if clean.is_empty() {
        return format!("// {trimmed}");
    }

    let words: Vec<&str> = clean.split_whitespace().collect();
    let camel = |slice: &[&str]| to_identifier(slice, dialect);
    let quoted = |slice: &[&str]| escape_string(&slice.join(" "));

    if words.len() == 1 {
        let id = camel(&words);
        return match dialect {
            CodeDialect::TypeScript if is_question => format!("await {id}();"),
            CodeDialect::TypeScript if is_exclaim => format!("throw {id}();"),
            CodeDialect::TypeScript => format!("{id}();"),
            CodeDialect::Rust if is_question => format!("{id}()?;"),
            CodeDialect::Rust if is_exclaim => format!("assert!({id}());"),
            CodeDialect::Rust => format!("{id}();"),
        };
    }

    if words.len() == 2 {
        let first = camel(&words[..1]);
        let second = camel(&words[1..2]);
        return match dialect {
            CodeDialect::TypeScript if is_question => format!("await {first}.{second}();"),
            CodeDialect::TypeScript if index % 4 == 2 => {
                format!("return {first}.{second}();")
            }
            CodeDialect::TypeScript => format!("{first}.{second}();"),
            CodeDialect::Rust if is_question => format!("{first}.{second}()?;"),
            CodeDialect::Rust if index % 4 == 2 => {
                format!("Some({first}.{second}())")
            }
            CodeDialect::Rust => format!("{first}.{second}();"),
        };
    }

    let first_word = words[0].to_ascii_lowercase();
    if matches!(
        first_word.as_str(),
        "if" | "when"
            | "while"
            | "since"
            | "until"
            | "unless"
            | "kalau"
            | "jika"
            | "saat"
            | "ketika"
            | "bila"
            | "waktu"
            | "karena"
            | "biar"
    ) && words.len() >= 4
    {
        let obj = camel(&words[1..2]);
        let method = camel(&words[2..3]);
        let arg = quoted(&words[3..]);
        return match dialect {
            CodeDialect::TypeScript => format!("if ({obj}.{method}(\"{arg}\"))"),
            CodeDialect::Rust => format!("if {obj}.{method}(\"{arg}\")"),
        };
    }

    let split_at = if words.len() >= 5 { 2 } else { 1 };
    let head = camel(&words[..1]);
    let call = camel(&words[1..=split_at.min(words.len() - 2)]);
    let arg_start = 1 + split_at.min(words.len() - 2);
    let tail = quoted(&words[arg_start..]);

    let mut out = String::new();
    match dialect {
        CodeDialect::TypeScript => {
            if is_question {
                let _ = write!(out, "await {head}.{call}(\"{tail}\") ?? null;");
            } else if is_negation {
                let _ = write!(out, "return {head}.{call}(\"{tail}\") ?? undefined;");
            } else if is_exclaim {
                let _ = write!(out, "return {head}.{call}(\"{tail}\")!;");
            } else {
                match index % 4 {
                    0 => {
                        let _ = write!(out, "{head}.{call}(\"{tail}\");");
                    }
                    1 => {
                        let _ = write!(out, "await {head}.{call}(\"{tail}\");");
                    }
                    2 => {
                        let _ = write!(out, "return {head}.{call}(\"{tail}\");");
                    }
                    _ => {
                        let _ = write!(out, "if ({head}) {call}(\"{tail}\");");
                    }
                }
            }
        }
        CodeDialect::Rust => {
            if is_question {
                let _ = write!(out, "{head}.{call}(\"{tail}\")?;");
            } else if is_negation {
                let _ = write!(out, "return Err({head}.{call}(\"{tail}\"));");
            } else if is_exclaim {
                let _ = write!(out, "Some({head}.{call}(\"{tail}\"))");
            } else {
                match index % 4 {
                    0 => {
                        let _ = write!(out, "{head}.{call}(\"{tail}\");");
                    }
                    1 => {
                        let _ = write!(out, "match {head} {{ _ => {call}(\"{tail}\") }}");
                    }
                    2 => {
                        let _ = write!(out, "return Ok({head}.{call}(\"{tail}\"));");
                    }
                    _ => {
                        let _ = write!(out, "{head}.{call}(\"{tail}\").await;");
                    }
                }
            }
        }
    }
    out
}

fn has_negation(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "can't", "cant", "don't", "dont", "won't", "never", "nothing", "couldn't", "tidak", "tak ",
        "bukan", "jangan",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn to_identifier(words: &[&str], dialect: CodeDialect) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in words {
        let cleaned: String = raw
            .chars()
            .filter(|ch| ch.is_alphanumeric() || *ch == '_')
            .collect();
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    if parts.is_empty() {
        return "verse".to_owned();
    }

    match dialect {
        CodeDialect::TypeScript => {
            let mut out = String::new();
            for (index, part) in parts.iter().enumerate() {
                if index == 0 {
                    out.push_str(&part.to_lowercase());
                } else {
                    let mut chars = part.chars();
                    if let Some(first) = chars.next() {
                        for upper in first.to_uppercase() {
                            out.push(upper);
                        }
                        out.push_str(&chars.as_str().to_lowercase());
                    }
                }
            }
            if out.starts_with(|ch: char| ch.is_ascii_digit()) {
                format!("_{out}")
            } else {
                out
            }
        }
        CodeDialect::Rust => {
            let mut out = parts
                .into_iter()
                .map(|part| part.to_lowercase())
                .collect::<Vec<_>>()
                .join("_");
            if out.starts_with(|ch: char| ch.is_ascii_digit()) {
                out.insert(0, '_');
            }
            out
        }
    }
}

fn escape_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}
