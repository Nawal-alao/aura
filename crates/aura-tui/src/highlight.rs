//! Syntax highlighting for fenced code blocks.
//!
//! The language arrives on its fence -- ` ```rust ` -- and this is what Aura
//! makes of it. There are no grammar tables and no parser behind this: a
//! reader in a terminal does not need a compiler's opinion of the code, they
//! need strings to look like strings and comments to look like comments. So
//! the scanner asks each language the few questions that get them there --
//! where a comment begins, where a string begins, which words are reserved,
//! what a number looks like -- and a colour follows the answer.
//!
//! A language Aura does not know is not guessed at: [`highlight_lines`] hands
//! it back plain, because colouring code by a language it was never written
//! in is decoration wearing the costume of help.

use aura_theme::{Rgb, Theme};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// The faintest a token may sit against the panel it is drawn on. Code is read
/// long and small, so a hue that only just exists is one the reader has to
/// squint at: every colour is lifted until it is legible where it lands.
const MIN_CONTRAST: f32 = 3.5;

/// Converts an aura_theme Rgb to ratatui Color.
fn rgb(value: Rgb) -> Color {
    Color::Rgb(value.r, value.g, value.b)
}

/// What a run of source was, before it was given a colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// An identifier, a space, a piece of prose the scanner has no name for.
    Plain,
    /// A reserved word.
    Keyword,
    /// A type, a constant, a name the language itself defines.
    Type,
    /// A name called as a function, and Rust's macros.
    Function,
    /// A string, a character literal, a triple-quoted document.
    String,
    /// A number, in whatever base the language spells it in.
    Number,
    /// A comment, and everything the line after `//` had to say.
    Comment,
    /// The name half of a `key: value`.
    Key,
    /// A preprocessor direction, which C reads from `#` to the line's end.
    Directive,
    /// A shell parameter: `$name`, `${name}`.
    Variable,
    /// Punctuation, one character at a time.
    Operator,
}

/// How a name or a string announces itself as the key of a pair.
#[derive(Clone, Copy)]
struct KeyAfter {
    /// The punctuation that follows it: `:` for JSON and YAML, `=` for TOML.
    marker: char,
    /// Whether the marker has to be followed by a break. YAML says
    /// `key: value` and never `key:value`, so requiring the space is what
    /// keeps `http://host` from reading as a key named `http`.
    needs_space: bool,
}

/// A region of source that may outlive its own line: a block comment, a
/// triple-quoted string. The class is what the whole region reads as.
struct Region {
    open: &'static str,
    close: &'static str,
    class: Class,
}

/// Everything the scanner needs to know about one language. Nothing here
/// tries to be a grammar: it is the handful of facts that decide where one
/// kind of token ends and the next begins.
struct Spec {
    /// Sequences that comment away the rest of the line.
    line_comment: &'static [&'static str],
    /// Regions that may span lines.
    regions: &'static [Region],
    /// Openers of a one-line string, tried longest first so `"""` is not read
    /// as an empty string and then some stray quotes.
    strings: &'static [&'static str],
    /// Reserved words.
    keyword: &'static [&'static str],
    /// Names of types and builtins worth telling apart from a call.
    type_name: &'static [&'static str],
    /// How a name or a string says it is a key, if this language says so.
    key_after: Option<KeyAfter>,
    /// Whether `$` opens a parameter.
    shell_var: bool,
    /// Whether `#` opens a preprocessor line.
    hash_directive: bool,
    /// Whether `'` opens a character literal -- and, when it does not close,
    /// is an apostrophe the scanner leaves as punctuation.
    char_lit: bool,
    /// Whether a name may contain dots, as TOML's `server.port` does.
    dotted_ident: bool,
    /// Whether reserved words are matched without regard to case, as SQL's
    /// shouting is written and read.
    case_insensitive: bool,
    /// Whether `name!(...)` is a macro rather than a name and an operator.
    bang_macro: bool,
}

/// The fields almost every language leaves alone: nothing shell-shaped, no
/// preprocessor, no character literals, no dotted names, and case that
/// matters.
const PLAIN: Spec = Spec {
    line_comment: &[],
    regions: &[],
    strings: &[],
    keyword: &[],
    type_name: &[],
    key_after: None,
    shell_var: false,
    hash_directive: false,
    char_lit: false,
    dotted_ident: false,
    case_insensitive: false,
    bang_macro: false,
};

static RUST: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\""],
    keyword: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while",
    ],
    type_name: &[
        "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32",
        "i64", "i128", "isize", "f32", "f64", "String", "Vec", "Option", "Result", "Box", "Rc",
        "Arc", "Cell", "RefCell", "HashMap", "HashSet", "BTreeMap", "BTreeSet", "Some", "None",
        "Ok", "Err", "Iterator", "Path", "PathBuf", "Duration", "Instant",
    ],
    char_lit: true,
    bang_macro: true,
    ..PLAIN
};

static BASH: Spec = Spec {
    line_comment: &["#"],
    strings: &["\"", "'"],
    keyword: &[
        "if", "then", "else", "elif", "fi", "case", "esac", "for", "while", "until", "do", "done",
        "in", "function", "select", "time", "coproc", "return", "break", "continue", "local",
        "export", "declare", "typeset", "readonly", "unset", "shift", "trap", "eval", "exec",
        "exit", "source", "true", "false",
    ],
    shell_var: true,
    ..PLAIN
};

static JSON: Spec = Spec {
    strings: &["\""],
    keyword: &["true", "false", "null"],
    key_after: Some(KeyAfter {
        marker: ':',
        needs_space: false,
    }),
    ..PLAIN
};

static PYTHON: Spec = Spec {
    line_comment: &["#"],
    regions: &[
        Region {
            open: "\"\"\"",
            close: "\"\"\"",
            class: Class::String,
        },
        Region {
            open: "'''",
            close: "'''",
            class: Class::String,
        },
    ],
    strings: &["\"", "'"],
    keyword: &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is",
        "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with",
        "yield", "match", "case", "True", "False", "None", "self",
    ],
    type_name: &[
        "int",
        "float",
        "str",
        "bool",
        "bytes",
        "bytearray",
        "list",
        "dict",
        "set",
        "tuple",
        "frozenset",
        "object",
        "type",
        "super",
        "range",
        "Exception",
        "ValueError",
        "TypeError",
        "KeyError",
        "RuntimeError",
        "StopIteration",
        "ImportError",
        "BaseException",
    ],
    ..PLAIN
};

/// One scanner for the whole JavaScript family: JS, JSX, TS and TSX share
/// every token the difference turns on, and a TypeScript word (`interface`,
/// `readonly`) is only ever met in TypeScript. The type words of TypeScript
/// live in `type_name` rather than `keyword`, so a `type` a JavaScript author
/// named for themselves is not painted as reserved.
static ECMASCRIPT: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\"", "'", "`"],
    keyword: &[
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "namespace",
        "new",
        "of",
        "package",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "satisfies",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
        "abstract",
        "declare",
        "keyof",
        "infer",
        "true",
        "false",
        "null",
        "undefined",
    ],
    type_name: &[
        "Array",
        "Object",
        "String",
        "Number",
        "Boolean",
        "Promise",
        "Map",
        "Set",
        "WeakMap",
        "WeakSet",
        "Symbol",
        "Error",
        "TypeError",
        "RegExp",
        "Date",
        "Math",
        "JSON",
        "console",
        "window",
        "document",
        "number",
        "string",
        "boolean",
        "any",
        "unknown",
        "never",
        "object",
        "symbol",
        "bigint",
        "type",
    ],
    ..PLAIN
};

static GO: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\"", "'", "`"],
    keyword: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
        "nil",
        "true",
        "false",
        "iota",
    ],
    type_name: &[
        "bool",
        "byte",
        "complex64",
        "complex128",
        "error",
        "float32",
        "float64",
        "int",
        "int8",
        "int16",
        "int32",
        "int64",
        "rune",
        "string",
        "uint",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "uintptr",
        "any",
    ],
    char_lit: true,
    ..PLAIN
};

static C: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\""],
    keyword: &[
        "auto",
        "break",
        "case",
        "const",
        "continue",
        "default",
        "do",
        "else",
        "enum",
        "extern",
        "for",
        "goto",
        "if",
        "inline",
        "register",
        "restrict",
        "return",
        "sizeof",
        "static",
        "struct",
        "switch",
        "typedef",
        "union",
        "volatile",
        "while",
        "_Alignas",
        "_Alignof",
        "_Atomic",
        "_Bool",
        "_Complex",
        "_Generic",
        "_Imaginary",
        "_Noreturn",
        "_Static_assert",
        "_Thread_local",
        "true",
        "false",
    ],
    type_name: &[
        "char",
        "double",
        "float",
        "int",
        "short",
        "long",
        "signed",
        "unsigned",
        "void",
        "size_t",
        "ssize_t",
        "ptrdiff_t",
        "intptr_t",
        "uintptr_t",
        "int8_t",
        "int16_t",
        "int32_t",
        "int64_t",
        "uint8_t",
        "uint16_t",
        "uint32_t",
        "uint64_t",
        "FILE",
        "NULL",
        "va_list",
        "wchar_t",
    ],
    hash_directive: true,
    char_lit: true,
    ..PLAIN
};

static CPP: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\""],
    keyword: &[
        "auto",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "constexpr",
        "consteval",
        "continue",
        "co_await",
        "co_return",
        "co_yield",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "explicit",
        "export",
        "extern",
        "final",
        "for",
        "friend",
        "goto",
        "if",
        "inline",
        "namespace",
        "new",
        "noexcept",
        "nullptr",
        "operator",
        "override",
        "private",
        "protected",
        "public",
        "register",
        "reinterpret_cast",
        "requires",
        "return",
        "sizeof",
        "static",
        "static_assert",
        "static_cast",
        "struct",
        "switch",
        "template",
        "this",
        "throw",
        "try",
        "typedef",
        "typeid",
        "typename",
        "union",
        "using",
        "virtual",
        "volatile",
        "while",
        "true",
        "false",
    ],
    type_name: &[
        "char",
        "double",
        "float",
        "int",
        "short",
        "long",
        "signed",
        "unsigned",
        "void",
        "bool",
        "size_t",
        "ssize_t",
        "ptrdiff_t",
        "intptr_t",
        "uintptr_t",
        "int8_t",
        "int16_t",
        "int32_t",
        "int64_t",
        "uint8_t",
        "uint16_t",
        "uint32_t",
        "uint64_t",
        "FILE",
        "NULL",
        "wchar_t",
        "string",
        "vector",
        "map",
        "set",
        "unordered_map",
        "unordered_set",
        "shared_ptr",
        "unique_ptr",
        "weak_ptr",
        "optional",
        "pair",
        "tuple",
        "array",
        "string_view",
        "variant",
        "cout",
        "cin",
        "cerr",
        "clog",
        "endl",
        "std",
    ],
    hash_directive: true,
    char_lit: true,
    ..PLAIN
};

static JAVA: Spec = Spec {
    line_comment: &["//"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["\""],
    keyword: &[
        "abstract",
        "assert",
        "break",
        "case",
        "catch",
        "class",
        "continue",
        "default",
        "do",
        "else",
        "enum",
        "extends",
        "final",
        "finally",
        "for",
        "goto",
        "if",
        "implements",
        "import",
        "instanceof",
        "interface",
        "native",
        "new",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "sealed",
        "static",
        "strictfp",
        "super",
        "switch",
        "synchronized",
        "this",
        "throw",
        "throws",
        "transient",
        "try",
        "var",
        "volatile",
        "while",
        "record",
        "permits",
        "yield",
        "true",
        "false",
        "null",
    ],
    type_name: &[
        "int",
        "long",
        "double",
        "float",
        "boolean",
        "char",
        "byte",
        "short",
        "void",
        "String",
        "Integer",
        "Double",
        "Float",
        "Boolean",
        "Character",
        "Byte",
        "Short",
        "Long",
        "Object",
        "List",
        "ArrayList",
        "LinkedList",
        "Map",
        "HashMap",
        "HashSet",
        "Set",
        "System",
        "Math",
        "Optional",
        "Stream",
        "Thread",
        "Exception",
        "RuntimeException",
        "IOException",
        "Override",
        "Comparator",
    ],
    char_lit: true,
    ..PLAIN
};

static YAML: Spec = Spec {
    line_comment: &["#"],
    strings: &["\"", "'"],
    keyword: &[
        "true", "false", "yes", "no", "on", "off", "null", "True", "False", "TRUE", "FALSE", "Yes",
        "No", "YES", "NO", "On", "Off", "ON", "OFF", "Null", "NULL",
    ],
    key_after: Some(KeyAfter {
        marker: ':',
        needs_space: true,
    }),
    dotted_ident: true,
    ..PLAIN
};

static TOML: Spec = Spec {
    line_comment: &["#"],
    regions: &[
        Region {
            open: "\"\"\"",
            close: "\"\"\"",
            class: Class::String,
        },
        Region {
            open: "'''",
            close: "'''",
            class: Class::String,
        },
    ],
    strings: &["\"", "'"],
    keyword: &["true", "false"],
    key_after: Some(KeyAfter {
        marker: '=',
        needs_space: false,
    }),
    dotted_ident: true,
    ..PLAIN
};

/// SQL shouts its reserved words, so they are stored lowercase and matched
/// that way: the reader wrote `SELECT`, the scanner reads `select`.
static SQL: Spec = Spec {
    line_comment: &["--"],
    regions: &[Region {
        open: "/*",
        close: "*/",
        class: Class::Comment,
    }],
    strings: &["'", "\""],
    keyword: &[
        "add",
        "all",
        "alter",
        "analyze",
        "and",
        "any",
        "as",
        "asc",
        "between",
        "by",
        "cascade",
        "case",
        "cast",
        "check",
        "column",
        "commit",
        "constraint",
        "create",
        "cross",
        "database",
        "default",
        "delete",
        "desc",
        "distinct",
        "drop",
        "else",
        "end",
        "except",
        "exists",
        "explain",
        "false",
        "filter",
        "first",
        "for",
        "foreign",
        "from",
        "full",
        "group",
        "having",
        "ilike",
        "in",
        "index",
        "inner",
        "insert",
        "intersect",
        "into",
        "is",
        "join",
        "key",
        "last",
        "left",
        "like",
        "limit",
        "natural",
        "not",
        "null",
        "nulls",
        "offset",
        "on",
        "or",
        "order",
        "outer",
        "over",
        "partition",
        "primary",
        "references",
        "returning",
        "revoke",
        "right",
        "rollback",
        "row",
        "rows",
        "select",
        "set",
        "some",
        "table",
        "then",
        "transaction",
        "true",
        "truncate",
        "union",
        "unique",
        "update",
        "using",
        "values",
        "view",
        "when",
        "where",
        "with",
    ],
    type_name: &[
        "bigint",
        "boolean",
        "bool",
        "char",
        "date",
        "datetime",
        "decimal",
        "double",
        "float",
        "int",
        "integer",
        "json",
        "jsonb",
        "numeric",
        "real",
        "serial",
        "smallint",
        "text",
        "time",
        "timestamp",
        "uuid",
        "varchar",
    ],
    case_insensitive: true,
    ..PLAIN
};

static LUA: Spec = Spec {
    line_comment: &["--"],
    regions: &[Region {
        open: "--[[",
        close: "]]",
        class: Class::Comment,
    }],
    strings: &["\"", "'"],
    keyword: &[
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if",
        "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
    ],
    ..PLAIN
};

/// What Aura knows about the language named on a fence.
///
/// A fence can carry more than a language -- ` ```rust,ignore `, a title, a
/// shebang -- so only its first word is read, and it is read without regard
/// to case: `Rust` and `rust` are the same code.
fn spec_for(lang: &str) -> Option<&'static Spec> {
    let lang = lang
        .trim()
        .split([' ', ',', ':', '\t'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match lang.as_str() {
        "rust" | "rs" => Some(&RUST),
        "bash" | "sh" | "shell" | "zsh" | "console" | "terminal" => Some(&BASH),
        "json" => Some(&JSON),
        "python" | "python3" | "python2" | "py" => Some(&PYTHON),
        "javascript" | "js" | "jsx" | "mjs" | "cjs" | "node" => Some(&ECMASCRIPT),
        "typescript" | "ts" | "tsx" => Some(&ECMASCRIPT),
        "go" | "golang" => Some(&GO),
        "c" | "h" => Some(&C),
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" => Some(&CPP),
        "java" => Some(&JAVA),
        "yaml" | "yml" => Some(&YAML),
        "toml" => Some(&TOML),
        "sql" => Some(&SQL),
        "lua" => Some(&LUA),
        _ => None,
    }
}

/// One run of source and what the scanner read it as.
type Token<'a> = (&'a str, Class);

/// One block of source, split into styled spans: one vector per line.
///
/// The language is the fence's. A language Aura has no scanner for comes back
/// as it arrived -- one span per line, on the block's own panel -- because a
/// guess about a language that was not used is a lie about what the reader is
/// looking at.
pub(crate) fn highlight_lines(lang: &str, source: &str, theme: &Theme) -> Vec<Vec<Span<'static>>> {
    let Some(spec) = spec_for(lang) else {
        return source
            .lines()
            .map(|line| {
                vec![Span::styled(
                    line.to_string(),
                    style_for(Class::Plain, theme),
                )]
            })
            .collect();
    };

    scan(spec, source)
        .into_iter()
        .map(|line| {
            line.into_iter()
                .map(|(text, class)| Span::styled(text.to_string(), style_for(class, theme)))
                .collect()
        })
        .collect()
}

/// Reads `source` against `spec`, one line of tokens at a time.
///
/// The region left open at the end of one line -- a block comment between its
/// `*/`, a docstring between its quotes -- is carried into the next, because
/// the newline it crossed is not where the thing it opened ends.
fn scan<'a>(spec: &Spec, source: &'a str) -> Vec<Vec<Token<'a>>> {
    let mut open: Option<(&'static str, Class)> = None;
    source
        .lines()
        .map(|line| scan_line(spec, line, &mut open))
        .collect()
}

/// Reads one line, continuing and updating the region `open` describes.
fn scan_line<'a>(
    spec: &Spec,
    line: &'a str,
    open: &mut Option<(&'static str, Class)>,
) -> Vec<Token<'a>> {
    let mut tokens: Vec<Token<'a>> = Vec::new();
    let mut rest = line;

    if let Some((close, class)) = *open {
        match rest.find(close) {
            Some(at) => {
                let end = at + close.len();
                push(&mut tokens, &rest[..end], class);
                rest = &rest[end..];
                *open = None;
            }
            None => {
                push(&mut tokens, rest, class);
                return tokens;
            }
        }
    }

    while !rest.is_empty() {
        // Whitespace is taken as itself, so a run of spans does not fragment
        // on every gap between two words.
        match rest.find(|c: char| !c.is_whitespace()) {
            Some(0) => {}
            Some(end) => {
                push(&mut tokens, &rest[..end], Class::Plain);
                rest = &rest[end..];
                continue;
            }
            None => {
                push(&mut tokens, rest, Class::Plain);
                break;
            }
        }

        // A region is tried before a line comment because Lua's `--[[` opens
        // one while its `--` ends one, and the longer reading is the true one.
        if let Some(region) = spec
            .regions
            .iter()
            .find(|region| rest.starts_with(region.open))
        {
            let body = &rest[region.open.len()..];
            match body.find(region.close) {
                Some(at) => {
                    let end = region.open.len() + at + region.close.len();
                    push(&mut tokens, &rest[..end], region.class);
                    rest = &rest[end..];
                }
                None => {
                    push(&mut tokens, rest, region.class);
                    *open = Some((region.close, region.class));
                    break;
                }
            }
            continue;
        }

        if spec.line_comment.iter().any(|mark| rest.starts_with(mark)) {
            push(&mut tokens, rest, Class::Comment);
            break;
        }

        if spec.hash_directive && rest.starts_with('#') {
            push(&mut tokens, rest, Class::Directive);
            break;
        }

        if let Some(opener) = spec
            .strings
            .iter()
            .filter(|mark| rest.starts_with(**mark))
            .max_by_key(|mark| mark.len())
        {
            let end = string_end(rest, opener);
            let (token, tail) = rest.split_at(end);
            let class = if key_follows(spec, tail) {
                Class::Key
            } else {
                Class::String
            };
            push(&mut tokens, token, class);
            rest = tail;
            continue;
        }

        let ch = rest.chars().next().expect("rest is not empty");

        if spec.char_lit && ch == '\'' {
            match char_literal_end(rest) {
                Some(end) => {
                    push(&mut tokens, &rest[..end], Class::String);
                    rest = &rest[end..];
                }
                None => {
                    push(&mut tokens, &rest[..1], Class::Operator);
                    rest = &rest[1..];
                }
            }
            continue;
        }

        if ch.is_ascii_digit() {
            let end = number_len(rest);
            push(&mut tokens, &rest[..end], Class::Number);
            rest = &rest[end..];
            continue;
        }

        if spec.shell_var && ch == '$' {
            let end = shell_var_len(rest);
            if end > 1 {
                push(&mut tokens, &rest[..end], Class::Variable);
                rest = &rest[end..];
                continue;
            }
        }

        if ch.is_alphabetic() || ch == '_' {
            let end = ident_len(rest, spec.dotted_ident);
            let word = &rest[..end];
            let tail = &rest[end..];
            let class = if key_follows(spec, tail) {
                Class::Key
            } else if list_has(spec.keyword, word, spec.case_insensitive) {
                Class::Keyword
            } else if list_has(spec.type_name, word, spec.case_insensitive) {
                Class::Type
            } else if macro_call(spec, tail) || tail.trim_start().starts_with('(') {
                Class::Function
            } else {
                Class::Plain
            };
            push(&mut tokens, word, class);
            rest = tail;
            continue;
        }

        // Everything else is punctuation, one character at a time: the
        // scanner does not need to know that `->` is one operator to give it
        // one colour.
        push(&mut tokens, &rest[..ch.len_utf8()], Class::Operator);
        rest = &rest[ch.len_utf8()..];
    }

    tokens
}

/// Records one run of source, dropping it when there is none, so no span is
/// ever built around nothing.
fn push<'a>(tokens: &mut Vec<Token<'a>>, text: &'a str, class: Class) {
    if !text.is_empty() {
        tokens.push((text, class));
    }
}

/// Whether what trails a name or a string is the punctuation that makes it a
/// key: `key:` in JSON and YAML, `key =` in TOML.
fn key_follows(spec: &Spec, tail: &str) -> bool {
    let Some(rule) = spec.key_after else {
        return false;
    };
    let tail = tail.trim_start();
    let Some(after) = tail.strip_prefix(rule.marker) else {
        return false;
    };
    if !rule.needs_space {
        return true;
    }
    match after.chars().next() {
        None => true,
        Some(next) => next.is_whitespace(),
    }
}

/// Whether `name!` opens a macro call: the `!` has to sit against the name
/// and open something, so `println!(...)` is one and `a != b` is a comparison
/// the scanner has already read as two names and an operator.
fn macro_call(spec: &Spec, tail: &str) -> bool {
    spec.bang_macro
        && tail
            .strip_prefix('!')
            .is_some_and(|after| matches!(after.chars().next(), Some('(' | '[' | '{')))
}

/// Whether `word` is one of `list`, with or without regard to case.
fn list_has(list: &[&str], word: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        let word = word.to_ascii_lowercase();
        list.contains(&word.as_str())
    } else {
        list.contains(&word)
    }
}

/// Where the string opening `text` ends: the first closer the source did not
/// escape, or the end of the line when it never closes one.
fn string_end(text: &str, opener: &str) -> usize {
    let mut chars = text[opener.len()..].char_indices();
    while let Some((offset, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if text[opener.len() + offset..].starts_with(opener) {
            return opener.len() + offset + opener.len();
        }
    }
    text.len()
}

/// Where a character literal ends, or `None` when the quote has no partner
/// near enough to be one.
///
/// A lifetime is an apostrophe with no quote beside it: colouring from there
/// to the next apostrophe on the line would paint a stranger's code green,
/// so a literal only counts when what it holds stays small and unbroken --
/// `'a'`, `'\n'`, `'\u{41}'` are literals, and `Foo<'a, 'b>` is punctuation.
fn char_literal_end(text: &str) -> Option<usize> {
    let body = text.get(1..)?;
    let at = body.find('\'')?;
    let inner = body.get(..at)?;
    if inner.len() > 10 || inner.chars().any(|c| c.is_whitespace() || c == ',') {
        return None;
    }
    Some(1 + at + 1)
}

/// How much of `text` is one number: digits with their separators and base
/// prefixes, a dot only before another digit so `1.max()` stays a method call
/// and not a number named `1.max`, and a sign only behind an exponent.
fn number_len(text: &str) -> usize {
    let mut end = 0;
    let mut previous = ' ';
    for (offset, ch) in text.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            end = offset + 1;
        } else if ch == '.' {
            match text[offset + 1..].chars().next() {
                Some(next) if next.is_ascii_digit() => end = offset + 1,
                _ => break,
            }
        } else if (ch == '+' || ch == '-') && matches!(previous, 'e' | 'E') {
            end = offset + 1;
        } else {
            break;
        }
        previous = ch;
    }
    end
}

/// How much of `text` is one shell parameter: `$name`, `${name}`, `$1`. A `$`
/// that opens nothing (`$(cmd)`) is not one, and stays punctuation.
fn shell_var_len(text: &str) -> usize {
    let body = &text[1..];
    if body.starts_with('{') {
        return match body.find('}') {
            Some(at) => 1 + at + 1,
            None => text.len(),
        };
    }
    match body.find(|c: char| !(c.is_alphanumeric() || c == '_')) {
        Some(end) => 1 + end,
        None => text.len(),
    }
}

/// How much of `text` is one name: letters, digits and underscores, with dots
/// only where the language joins them into a single name (TOML's
/// `server.port`) rather than reading the dot as punctuation.
fn ident_len(text: &str, dotted: bool) -> usize {
    let mut end = 0;
    let mut chars = text.char_indices();
    while let Some((offset, ch)) = chars.next() {
        if ch.is_alphanumeric() || ch == '_' {
            end = offset + ch.len_utf8();
        } else if dotted && ch == '.' {
            let mut next = chars.clone();
            match next.next() {
                Some((_, follow)) if follow.is_alphabetic() || follow == '_' => {
                    end = offset + 1;
                }
                _ => break,
            }
        } else {
            break;
        }
    }
    end
}

/// The colour a token of this kind is drawn in, on the block's own panel.
///
/// Every colour is checked against that panel and not against the message
/// behind it: a hue that reads on one background can disappear on the other,
/// and the reader is looking at the code, not at the difference.
fn style_for(class: Class, theme: &Theme) -> Style {
    let (colour, italic) = match class {
        Class::Plain => (theme.foreground, false),
        Class::Keyword => (theme.magenta, false),
        Class::Type => (theme.cyan, false),
        Class::Function => (theme.blue, false),
        Class::String => (theme.green, false),
        Class::Number => (theme.yellow, false),
        Class::Comment => (theme.muted, true),
        Class::Key => (theme.accent, false),
        Class::Directive => (theme.magenta, false),
        Class::Variable => (theme.cyan, false),
        Class::Operator => (theme.muted, false),
    };
    let colour = colour.ensure_contrast(theme.surface_alt, theme.foreground, MIN_CONTRAST);
    let mut style = Style::default().fg(rgb(colour)).bg(rgb(theme.surface_alt));
    if italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tokens of a source Aura reads, one vector per line.
    fn read(lang: &str, source: &'static str) -> Vec<Vec<Token<'static>>> {
        let spec = spec_for(lang).expect("the test names a language Aura reads");
        scan(spec, source)
    }

    #[test]
    fn rust_reads_its_parts_apart() {
        let lines = read("rust", "let n = 42; // four");
        let line = &lines[0];
        assert!(line.contains(&("let", Class::Keyword)), "{line:?}");
        assert!(line.contains(&("n", Class::Plain)), "{line:?}");
        assert!(line.contains(&("42", Class::Number)), "{line:?}");
        assert!(line.contains(&("// four", Class::Comment)), "{line:?}");
    }

    /// The two apostrophes a Rust line can hold are not the same thing: one
    /// closes a literal, the other only opens a lifetime, and painting the
    /// span between two lifetimes as a string would colour half the line.
    #[test]
    fn a_character_literal_is_a_string_and_a_lifetime_is_not() {
        let lines = read("rust", "let c = 'a'; let s: &'static str = \"x\";");
        let line = &lines[0];
        assert!(line.contains(&("'a'", Class::String)), "{line:?}");
        assert!(
            !line
                .iter()
                .any(|(text, class)| *class == Class::String && text.contains("static")),
            "a lifetime was read as a literal: {line:?}"
        );
    }

    /// A macro is a name with something opened right after it; a comparison
    /// is not, however the author spaced it.
    #[test]
    fn a_macro_is_a_call_and_a_comparison_is_not() {
        let lines = read("rust", "println!(\"hi\"); if a != b {}");
        let line = &lines[0];
        assert!(line.contains(&("println", Class::Function)), "{line:?}");
        assert!(line.contains(&("a", Class::Plain)), "{line:?}");
    }

    #[test]
    fn sql_matches_its_reserved_words_in_any_case() {
        let lines = read("sql", "SELECT name FROM users");
        assert!(
            lines[0].contains(&("SELECT", Class::Keyword)),
            "{:?}",
            lines[0]
        );
    }

    #[test]
    fn a_json_key_is_read_as_a_key() {
        let lines = read("json", "{\"a\": 1}");
        assert!(lines[0].contains(&("\"a\"", Class::Key)), "{:?}", lines[0]);
        assert!(lines[0].contains(&("1", Class::Number)), "{:?}", lines[0]);
    }

    /// YAML's rule is `key: value`, never `key:value` -- and that space is
    /// what keeps the scheme of a URL from reading as a key named `http`.
    #[test]
    fn a_url_after_a_colon_is_not_a_key() {
        let lines = read("yaml", "url: http://host/path");
        let line = &lines[0];
        assert!(line.contains(&("url", Class::Key)), "{line:?}");
        assert!(
            !line
                .iter()
                .any(|(text, class)| *text == "http" && *class == Class::Key),
            "the scheme was read as a key: {line:?}"
        );
    }

    #[test]
    fn a_shell_parameter_is_one_run() {
        let lines = read("bash", "echo $HOME # there");
        assert!(
            lines[0].contains(&("$HOME", Class::Variable)),
            "{:?}",
            lines[0]
        );
        assert!(
            lines[0].contains(&("# there", Class::Comment)),
            "{:?}",
            lines[0]
        );
    }

    /// A docstring crosses lines, and the newline inside it is not where it
    /// stops being a string.
    #[test]
    fn a_python_docstring_is_a_string_on_both_of_its_lines() {
        let lines = read("python", "def f():\n    \"\"\"doc\n    end\"\"\"\nnext");
        assert!(
            lines[1].iter().any(|(_, class)| *class == Class::String),
            "{:?}",
            lines[1]
        );
        assert!(
            lines[2].iter().all(|(_, class)| *class == Class::String),
            "{:?}",
            lines[2]
        );
        assert!(lines[3].contains(&("next", Class::Plain)), "{:?}", lines[3]);
    }

    /// A language with no scanner gets no opinion: one span, as written.
    #[test]
    fn an_unrecognised_language_is_left_alone() {
        let theme = Theme::default();
        let lines = highlight_lines("cobol", "MOVE 1 TO X.", &theme);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 1, "no guessing, no splits: {lines:?}");
        assert!(
            lines[0][0].style.bg.is_some(),
            "it still sits on the block's own panel"
        );
    }

    /// The fence can carry annotations beside the language, and the first
    /// word is the only one that names it.
    #[test]
    fn a_fence_annotation_does_not_name_the_language() {
        assert!(spec_for("rust,ignore").is_some());
        assert!(spec_for("RUST").is_some());
        assert!(spec_for("").is_none());
        assert!(spec_for("brainfuck").is_none());
    }
}
