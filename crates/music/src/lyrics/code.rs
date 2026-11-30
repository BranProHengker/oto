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
    /// Primary sung words and identifiers (bright VS Code sky tint + active glow).
    Lyric,
    /// Called functions or methods before `(` (bright VS Code yellow + active glow).
    Function,
    /// Quoted lyric phrases inside strings (bright VS Code peach + active glow).
    StringLiteral,
    /// Types and PascalCase constructors (`Promise`, `void`, `Memory`, `Some`) (soft teal).
    Type,
    /// Language scaffolding such as `let`, `match`, `return`, `const`, `await` (muted purple).
    Keyword,
    /// Backing vocals or inline comments `// ...` (muted italic green).
    Comment,
    /// Punctuation and operators `&`, `::`, `=>`, `{`, `}`, `(`, `)`, `;` (dimmed).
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

/// Default per-language starter header (`// title — artist`, import/use, function signature `{`)
/// and closing `}` footer for the top and bottom of a code-style lyrics sheet.
pub fn starter_pack(title: &str, artist: &str, dialect: CodeDialect) -> (Vec<CodeLine>, CodeLine) {
    let title_clean = title.trim();
    let artist_clean = artist.trim();
    let comment = match (title_clean.is_empty(), artist_clean.is_empty()) {
        (false, false) => format!("// {title_clean} — {artist_clean}"),
        (false, true) => format!("// {title_clean}"),
        (true, false) => format!("// {artist_clean}"),
        (true, true) => "// now playing".to_owned(),
    };
    let slug_words = ascii_slug_words(title_clean);
    let word_refs: Vec<&str> = slug_words.iter().map(String::as_str).collect();
    let fn_name = if word_refs.is_empty() {
        match dialect {
            CodeDialect::TypeScript => "playSong".to_owned(),
            CodeDialect::Rust => "play_song".to_owned(),
        }
    } else {
        to_identifier(&word_refs, dialect)
    };
    let ts_module = to_identifier(&word_refs, CodeDialect::TypeScript);
    let ts_module = if ts_module == "verse" {
        "song"
    } else {
        ts_module.as_str()
    };

    let header_lines = match dialect {
        CodeDialect::TypeScript => [
            comment,
            format!("import {{ memory, feelings }} from \"./{ts_module}\";"),
            format!("async function {fn_name}(): Promise<void> {{"),
        ],
        CodeDialect::Rust => [
            comment,
            "use feelings::Memory;".to_owned(),
            format!("fn {fn_name}() {{"),
        ],
    };

    let header = header_lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| tokenize_line(&line, dialect, i == 0))
        .collect();
    let footer = tokenize_line("}", dialect, false);
    (header, footer)
}

/// Code-style placeholder line shown in place of note icons during mid-song instrumental breaks.
pub fn interlude_line(dialect: CodeDialect) -> CodeLine {
    let text = match dialect {
        CodeDialect::TypeScript => "// ... instrumental break ...",
        CodeDialect::Rust => "// ... instrumental solo ...",
    };
    tokenize_line(text, dialect, true)
}

fn ascii_slug_words(title: &str) -> Vec<String> {
    let stripped = title
        .split(&['(', '[', '-'][..])
        .next()
        .unwrap_or(title)
        .trim();
    stripped
        .split_whitespace()
        .filter_map(|word| {
            let cleaned: String = word
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .collect();
            (!cleaned.is_empty()).then_some(cleaned)
        })
        .take(4)
        .collect()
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
        let after = rest[end..].trim_start();
        let role = if is_keyword(word, dialect) {
            TokenRole::Keyword
        } else if is_type_name(word, dialect) {
            TokenRole::Type
        } else if after.starts_with('(') || after.starts_with("::<") || after.starts_with("!(") {
            TokenRole::Function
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
                | "from"
                | "type"
                | "interface"
                | "typeof"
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
                | "crate"
                | "self"
                | "Self"
                | "true"
                | "false"
                | "unreachable"
        ),
    }
}

fn is_type_name(word: &str, dialect: CodeDialect) -> bool {
    let builtin = match dialect {
        CodeDialect::TypeScript => matches!(word, "void" | "Promise"),
        CodeDialect::Rust => matches!(
            word,
            "Some" | "None" | "Ok" | "Err" | "Option" | "Result" | "Box" | "Vec"
        ),
    };
    builtin
        || (word.len() > 1
            && word.chars().next().is_some_and(char::is_uppercase)
            && !word.chars().all(char::is_uppercase))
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
    let is_negation = has_negation(trimmed);
    let clean = trimmed.trim_end_matches(['?', '!', '.', ',']).trim();
    if clean.is_empty() {
        return format!("// {trimmed}");
    }

    let words: Vec<&str> = clean.split_whitespace().collect();
    let id = |slice: &[&str]| to_identifier(slice, dialect);

    if words.len() == 1 {
        let one = id(&words);
        return match dialect {
            CodeDialect::Rust if is_question => format!("{one}()?;"),
            _ => format!("{one}();"),
        };
    }

    if words.len() == 2 {
        let first = id(&words[..1]);
        let second = id(&words[1..2]);
        return match dialect {
            CodeDialect::TypeScript if index % 7 == 5 => {
                format!("const {first} = {second};")
            }
            CodeDialect::Rust if is_question => format!("{first}.{second}()?;"),
            _ => format!("{first}.{second}();"),
        };
    }

    let first_lower = words[0].to_ascii_lowercase();
    if matches!(
        first_lower.as_str(),
        "if" | "when" | "while" | "kalau" | "jika" | "saat" | "ketika" | "bila"
    ) && words.len() >= 3
    {
        let inner = nest_clauses(&words[1..], dialect);
        let head = id(&words[..1]);
        return match dialect {
            CodeDialect::TypeScript if matches!(first_lower.as_str(), "if" | "kalau" | "jika") => {
                format!("if ({inner});")
            }
            _ => format!("{head}({inner});"),
        };
    }

    if matches!(
        first_lower.as_str(),
        "wait" | "waiting" | "hope" | "hoping" | "tunggu" | "menunggu"
    ) && index % 3 == 0
    {
        let expr = nest_clauses(&words, dialect);
        return match dialect {
            CodeDialect::TypeScript => format!("await {expr};"),
            CodeDialect::Rust => format!("{expr}.await;"),
        };
    }

    if is_negation && index % 4 == 1 {
        let expr = nest_clauses(&words, dialect);
        return match dialect {
            CodeDialect::TypeScript => format!("return {expr} ?? null;"),
            CodeDialect::Rust => format!("return Err({expr});"),
        };
    }

    let expr = nest_clauses(&words, dialect);
    match dialect {
        CodeDialect::Rust if is_question => format!("{expr}?;"),
        _ => format!("{expr};"),
    }
}

fn nest_clauses(words: &[&str], dialect: CodeDialect) -> String {
    let clauses = split_clauses(words);
    build_chain(&clauses, dialect)
}

fn split_clauses<'a>(words: &'a [&'a str]) -> Vec<&'a [&'a str]> {
    if words.len() <= 3 {
        return vec![words];
    }

    let mut clauses: Vec<&'a [&'a str]> = Vec::new();
    let mut start = 0usize;
    for idx in 2..words.len() {
        let remaining = words.len() - idx;
        if remaining < 2 {
            break;
        }
        let lower = words[idx].to_ascii_lowercase();
        let at_boundary = is_clause_starter(lower.as_str()) || (idx - start >= 4);
        if at_boundary && idx - start >= 2 {
            clauses.push(&words[start..idx]);
            start = idx;
            if clauses.len() == 2 {
                break;
            }
        }
    }
    if start < words.len() {
        clauses.push(&words[start..]);
    }
    if clauses.len() == 1 && words.len() >= 4 {
        let mid = words.len() / 2;
        return vec![&words[..mid], &words[mid..]];
    }
    clauses
}

fn build_chain(clauses: &[&[&str]], dialect: CodeDialect) -> String {
    let Some((first, rest)) = clauses.split_first() else {
        return String::new();
    };
    let head = dot_pair(first, dialect);
    if rest.is_empty() {
        return format!("{head}()");
    }

    let inner = build_chain(rest, dialect);
    let inner_trimmed = inner.strip_suffix("()").unwrap_or(&inner);
    let first_of_next = rest[0][0].to_ascii_lowercase();
    if matches!(
        first_of_next.as_str(),
        "while" | "that" | "how" | "biar" | "agar"
    ) && clauses.len() >= 2
    {
        return match dialect {
            CodeDialect::TypeScript
                if (first_of_next == "while" || first_of_next == "that") && rest[0].len() > 1 =>
            {
                let mut combined = Vec::with_capacity(rest.len());
                combined.push(&rest[0][1..]);
                combined.extend_from_slice(&rest[1..]);
                let tail = build_chain(&combined, dialect);
                let body = tail.strip_suffix("()").unwrap_or(&tail);
                format!("{head}({first_of_next} => {body})")
            }
            CodeDialect::Rust if rest.len() >= 2 => format!("{head}(|| {inner_trimmed})"),
            _ => format!("{head}({inner_trimmed})"),
        };
    }
    format!("{head}({inner_trimmed})")
}

fn dot_pair(words: &[&str], dialect: CodeDialect) -> String {
    match words.len() {
        0 => String::new(),
        1 => to_identifier(words, dialect),
        2 => format!(
            "{}.{}",
            to_identifier(&words[..1], dialect),
            to_identifier(&words[1..2], dialect)
        ),
        _ => {
            let split = if words[0].len() <= 3 && words.len() >= 4 {
                2
            } else {
                1
            };
            format!(
                "{}.{}",
                to_identifier(&words[..split], dialect),
                to_identifier(&words[split..], dialect)
            )
        }
    }
}

fn is_clause_starter(word: &str) -> bool {
    matches!(
        word,
        "i" | "you"
            | "we"
            | "they"
            | "he"
            | "she"
            | "it"
            | "in"
            | "on"
            | "at"
            | "to"
            | "for"
            | "of"
            | "with"
            | "about"
            | "that"
            | "how"
            | "when"
            | "while"
            | "where"
            | "if"
            | "so"
            | "and"
            | "but"
            | "or"
            | "aku"
            | "kamu"
            | "kita"
            | "kau"
            | "yang"
            | "di"
            | "ke"
            | "dari"
            | "untuk"
            | "jadi"
            | "cuma"
            | "buat"
            | "mau"
            | "ada"
            | "sama"
            | "karena"
            | "biar"
            | "agar"
            | "saat"
            | "kalau"
    )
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
