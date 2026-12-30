// Copyright 2026 100monkeys AI, Inc.
// SPDX-License-Identifier: Apache-2.0
//
// Carried from `zaru-cli` commit f9deca3dd08c95b70c5bc8c12693b002f4dedfca,
// file `crates/zaru-cli/src/tools/codebase.rs`, with its four tests (AEGIS
// ADR-145 S8). Changed only where this crate differs: the module link below
// names `fs.search`'s module here, and `stem` spells the source's two
// `if let ... &&` chains as nested `if`s, because this workspace builds on
// edition 2021, whose rustfmt also lays out one test's assertion differently.
// A fix made here is not a fix in `zaru-cli`, nor the reverse.

//! Parser-backed code retrieval for [`super::builtin_search`].
//!
//! Every structural fact here comes from a Tree-sitter concrete syntax tree.
//! A source file that does not parse is not given a guessed declaration.

use std::path::Path;
use std::time::{Duration, Instant};
use tree_sitter::{Language, Node, ParseOptions, ParseState, Parser};

/// The largest file whose declarations are read, in bytes: 1 MiB.
const LARGEST_PARSED: usize = 1024 * 1024;

/// How long one file may take to parse.
const LONGEST_PARSE: Duration = Duration::from_secs(1);

/// How long one file may take to parse and to read.
const LONGEST_READ: Duration = Duration::from_secs(2);

/// How many levels a parsed file may have.
const MOST_LEVELS: usize = 500;

/// How many symbols are read from one file.
const MOST_SYMBOLS: usize = 200_000;

/// How much the symbols of one file may hold, in bytes: 64 MiB.
const MOST_HELD: usize = 64 * 1024 * 1024;

/// How many characters of context a symbol keeps.
const LONGEST_CONTEXT: usize = 240;

/// How long the names a symbol is declared inside may be together, in bytes.
const LONGEST_SCOPE: usize = 1_000;

/// A citable declaration, import, or reference from a concrete syntax tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Symbol {
    /// The path as the caller named it to [`collect`].
    pub(crate) path: String,
    /// The line it starts on, from 1.
    pub(crate) line: usize,
    /// What it is: `function`, `class`, `import`, `reference` and so on.
    pub(crate) kind: &'static str,
    /// Its name.
    pub(crate) name: String,
    /// The names it is declared inside, joined by `::`.
    pub(crate) scope: String,
    /// The comment lines just above it and the start of its text.
    pub(crate) context: String,
}

impl Symbol {
    /// Whether this declares something, rather than importing or using it.
    pub(crate) fn is_declaration(&self) -> bool {
        !matches!(self.kind, "import" | "reference")
    }

    /// How many bytes it holds.
    pub(crate) fn size(&self) -> usize {
        let texts = [&self.path, &self.name, &self.scope, &self.context];
        std::mem::size_of::<Self>() + texts.map(String::len).iter().sum::<usize>()
    }

    /// One row of an answer: its line, what it is, its name, where it is
    /// declared, and its context.
    pub(crate) fn row(&self) -> String {
        let scope = (!self.scope.is_empty()).then(|| format!(" in {}", self.scope));
        let context: String = self.context.trim().chars().take(160).collect();
        format!(
            "{}: {} {}{} — {}",
            self.line,
            self.kind,
            self.name,
            scope.unwrap_or_default(),
            context
        )
    }
}

/// Parse one supported file and collect only tree-derived facts. `false`,
/// and nothing collected, for a file past one of the limits above.
pub(crate) fn collect(path: &Path, text: &str, symbols: &mut Vec<Symbol>) -> bool {
    let Some(language) = language_for(path) else {
        return true;
    };
    if text.len() > LARGEST_PARSED {
        return false;
    }
    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return true;
    }
    let bytes = text.as_bytes();
    let started = Instant::now();
    let mut too_long = |_: &ParseState| started.elapsed() > LONGEST_PARSE;
    let Some(tree) = parser.parse_with_options(
        &mut |at, _| bytes.get(at..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut too_long)),
    ) else {
        return false;
    };
    if tree.root_node().has_error() {
        return true;
    }
    let before = symbols.len();
    let mut source = Source {
        path,
        text,
        until: started + LONGEST_READ,
        above: None,
    };
    let whole = visit(tree.root_node(), &mut source, symbols);
    if !whole {
        symbols.truncate(before);
    }
    whole
}

/// The declarations that share the most words with `query`, best first.
///
/// Until 2026-09-28 every word of the query had to name the same symbol as a
/// whole word, and uses and imports were offered beside declarations, so
/// "where is the retry logic" found nothing and a common name returned uses.
/// Now the question's small words are dropped, a word matches any form of
/// itself (`encrypted` matches `encrypts`), at least half the remaining words
/// must match, and only declarations are offered.
pub(crate) fn retrieve<'a>(symbols: &'a [Symbol], query: &str) -> Vec<&'a Symbol> {
    let query = query_terms(query);
    if query.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<(usize, &Symbol)> = symbols
        .iter()
        .filter(|symbol| symbol.is_declaration())
        .filter_map(|symbol| score(symbol, &query).map(|score| (score, symbol)))
        .collect();
    ranked.sort_by(|(ls, left), (rs, right)| {
        rs.cmp(ls)
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| left.name.cmp(&right.name))
    });
    ranked.into_iter().map(|(_, symbol)| symbol).collect()
}

/// The words of a query that carry meaning: split at case changes and
/// punctuation, lowercased, and without the small words of a question.
pub(crate) fn query_terms(query: &str) -> Vec<String> {
    const SMALL: [&str; 35] = [
        "a", "an", "and", "any", "are", "as", "at", "be", "by", "code", "do", "does", "for",
        "from", "handled", "how", "in", "into", "is", "it", "its", "of", "on", "or", "the", "this",
        "that", "to", "what", "when", "where", "which", "who", "why", "with",
    ];
    terms(query)
        .into_iter()
        .filter(|term| !SMALL.contains(&term.as_str()))
        .collect()
}

fn language_for(path: &Path) -> Option<Language> {
    Some(match path.extension()?.to_str()? {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        _ => return None,
    })
}

/// The file whose tree is read.
struct Source<'a> {
    path: &'a Path,
    text: &'a str,
    until: Instant,
    /// The row last asked for, and the comment just above it.
    above: Option<(usize, String)>,
}

/// Read every node of the tree under `root`, a parent before its children.
/// `false` when the tree is past one of the limits above.
fn visit(root: Node<'_>, source: &mut Source<'_>, symbols: &mut Vec<Symbol>) -> bool {
    let most = symbols.len() + MOST_SYMBOLS;
    let mut held = 0;
    let mut cursor = root.walk();
    // The scope of the nodes at each level, down to the cursor's.
    let mut scopes = vec![String::new()];
    loop {
        let scope = scopes.last().map_or("", String::as_str);
        let known = symbols.len();
        let within = read_node(cursor.node(), source, scope, symbols);
        if symbols.len() > most || within.len() > LONGEST_SCOPE {
            return false;
        }
        if let Some(symbol) = symbols.get(known) {
            held += symbol.size();
            if held > MOST_HELD || Instant::now() > source.until {
                return false;
            }
        }
        if cursor.goto_first_child() {
            if scopes.len() == MOST_LEVELS {
                return false;
            }
            scopes.push(within);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return true;
            }
            scopes.pop();
        }
    }
}

/// Collect what `node` itself says, and answer the scope of its children.
fn read_node(
    node: Node<'_>,
    source: &mut Source<'_>,
    scope: &str,
    symbols: &mut Vec<Symbol>,
) -> String {
    let text = source.text;
    let kind = node_kind(node.kind());
    // An `impl` block has no name; the type it is for scopes its methods.
    let name = node
        .child_by_field_name("name")
        .or_else(|| {
            (node.kind() == "impl_item")
                .then(|| node.child_by_field_name("type"))
                .flatten()
        })
        .and_then(|node| node_text(node, text));
    if let (Some(kind), Some(name)) = (kind, name) {
        push(source, node, kind, name, scope, symbols);
        if !matches!(kind, "import" | "reference") {
            return join_scope(scope, name);
        }
    } else if is_import(node.kind()) {
        let import = compact(node_text(node, text).unwrap_or_default());
        if !import.is_empty() {
            push(source, node, "import", &import, scope, symbols);
        }
    } else if node.kind() == "identifier" && is_reference(node) {
        if let Some(name) = node_text(node, text) {
            push(source, node, "reference", name, scope, symbols);
        }
    }
    scope.to_owned()
}

fn node_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "function_item"
        | "function_definition"
        | "function_declaration"
        | "method_declaration"
        | "method_definition" => "function",
        "struct_item" | "class_definition" | "class_declaration" => "class",
        "enum_item" | "enum_declaration" => "enum",
        "trait_item" | "interface_declaration" => "interface",
        "impl_item" => "implementation",
        "mod_item" | "module" => "module",
        "type_item" | "type_alias_declaration" | "type_declaration" => "type",
        "const_item" => "constant",
        _ => return None,
    })
}

fn is_import(kind: &str) -> bool {
    matches!(
        kind,
        "use_declaration"
            | "import_statement"
            | "import_from_statement"
            | "import_declaration"
            | "package_clause"
    )
}
fn is_reference(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    parent
        .child_by_field_name("name")
        .is_none_or(|name| name.id() != node.id())
}
fn push(
    source: &mut Source<'_>,
    node: Node<'_>,
    kind: &'static str,
    name: &str,
    scope: &str,
    symbols: &mut Vec<Symbol>,
) {
    symbols.push(Symbol {
        path: source.path.display().to_string(),
        line: node.start_position().row + 1,
        kind,
        name: name.to_owned(),
        scope: scope.to_owned(),
        context: excerpt(node, source),
    });
}
fn node_text<'a>(node: Node<'_>, text: &'a str) -> Option<&'a str> {
    text.get(node.byte_range())
}
fn join_scope(scope: &str, name: &str) -> String {
    if scope.is_empty() {
        name.to_owned()
    } else {
        format!("{scope}::{name}")
    }
}
fn compact(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// The first `most` characters of `text`.
fn start_of(text: &str, most: usize) -> &str {
    let end = text.char_indices().nth(most);
    end.map_or(text, |(at, _)| &text[..at])
}

/// The comment above `node` and the start of its text.
fn excerpt(node: Node<'_>, source: &mut Source<'_>) -> String {
    let text = source.text;
    // The comment is the same for every node of a row, and a row may hold
    // many: it is read once.
    let at = node.start_position();
    if source.above.as_ref().is_none_or(|(row, _)| *row != at.row) {
        let line = node.start_byte().saturating_sub(at.column);
        source.above = Some((at.row, comment_above(text, line)));
    }
    let above = match &source.above {
        Some((_, above)) => above.as_str(),
        None => "",
    };
    // 240 characters are kept, so 240 words are always enough.
    let words: Vec<&str> = node_text(node, text)
        .unwrap_or_default()
        .split_whitespace()
        .take(LONGEST_CONTEXT)
        .map(|word| start_of(word, LONGEST_CONTEXT))
        .collect();
    let context = format!("{above} {}", words.join(" "));
    start_of(&context, LONGEST_CONTEXT).to_owned()
}

/// The start of the comment block that ends just above the line that begins
/// at `line`, from its first line: a doc comment's summary comes first. At
/// most six lines of it. Read backwards, so the cost is the block's and not
/// the file's.
fn comment_above(text: &str, line: usize) -> String {
    let above = text.get(..line.saturating_sub(1)).unwrap_or_default();
    let mut leading: Vec<&str> = above
        .lines()
        .rev()
        .map(str::trim)
        .take_while(|line| {
            ["//", "#", "*", "/*", "\"\"\"", "--"]
                .iter()
                .any(|mark| line.starts_with(mark))
        })
        .take(40)
        .map(|line| start_of(line, LONGEST_CONTEXT))
        .collect();
    leading.reverse();
    leading.truncate(6);
    start_of(&leading.join(" "), LONGEST_CONTEXT).to_owned()
}
/// How well `symbol` answers `query`: `None` when fewer than half the words
/// match, or when none matches its name, scope or comment.
fn score(symbol: &Symbol, query: &[String]) -> Option<usize> {
    let name = terms(&symbol.name);
    let scope = terms(&symbol.scope);
    let context = terms(&symbol.context);
    let path = terms(&symbol.path);
    let has = |words: &[String], term: &str| words.iter().any(|word| same_word(word, term));
    let mut score = 0;
    let mut matched = 0;
    let mut in_the_symbol = false;
    for term in query {
        let points = if has(&name, term) {
            16
        } else if has(&scope, term) {
            10
        } else if has(&context, term) {
            5
        } else if has(&path, term) {
            2
        } else {
            0
        };
        if points > 0 {
            matched += 1;
            in_the_symbol |= points > 2;
        }
        score += points;
    }
    (in_the_symbol && matched * 2 >= query.len()).then_some(score)
}
/// Whether two lowercase words are forms of one word: equal once a common
/// ending is taken off, or one a start of the other of five letters or more.
fn same_word(left: &str, right: &str) -> bool {
    let (left, right) = (stem(left), stem(right));
    if left == right {
        return true;
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    short.len() >= 5 && long.starts_with(short)
}
/// A word without its commonest English ending.
fn stem(word: &str) -> &str {
    if let Some(root) = word.strip_suffix("ies") {
        if root.len() >= 3 {
            return root;
        }
    }
    for ending in ["ing", "ions", "ion", "ed", "es", "er", "s", "e", "y"] {
        if let Some(root) = word.strip_suffix(ending) {
            if root.len() >= 4 || (ending == "s" && root.len() >= 3) {
                return root;
            }
        }
    }
    word
}
fn terms(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut previous_lower = false;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            if character.is_ascii_uppercase() && previous_lower && !word.is_empty() {
                words.push(word.to_ascii_lowercase());
                word.clear();
            }
            previous_lower = character.is_ascii_lowercase();
            word.push(character);
        } else {
            if !word.is_empty() {
                words.push(word.to_ascii_lowercase());
                word.clear();
            }
            previous_lower = false;
        }
    }
    if !word.is_empty() {
        words.push(word.to_ascii_lowercase());
    }
    words.sort();
    words.dedup();
    words
}

#[cfg(test)]
mod tests {
    use super::{
        collect, query_terms, retrieve, same_word, LARGEST_PARSED, LONGEST_SCOPE, MOST_HELD,
        MOST_LEVELS,
    };
    use std::path::Path;

    /// The declarations of a file within the limits are read, and one past a
    /// limit gives none and says so.
    #[test]
    fn a_file_past_a_limit_gives_no_declarations() {
        let levels = |n: usize| {
            format!(
                "fn first() {{}} fn sum() {{ let a = {}1{}; }}",
                "(".repeat(n),
                ")".repeat(n)
            )
        };
        let long = |n: usize| format!("fn first() {{}}\n//{}\n", "x".repeat(n));
        let named = |n: usize| format!("fn first() {{}} mod {} {{}}", "m".repeat(n));
        for (text, whole) in [
            (levels(MOST_LEVELS / 2), true),
            (levels(MOST_LEVELS), false),
            (long(LARGEST_PARSED / 2), true),
            (long(LARGEST_PARSED), false),
            (named(LONGEST_SCOPE), true),
            (named(LONGEST_SCOPE + 1), false),
        ] {
            let mut symbols = Vec::new();
            assert_eq!(collect(Path::new("a.rs"), &text, &mut symbols), whole);
            assert_eq!(symbols.iter().any(|symbol| symbol.name == "first"), whole);
            assert_eq!(symbols.is_empty(), !whole);
        }
    }

    /// Every name of a row has the comment above the row, and the size of
    /// what is read from one file is held to a limit.
    #[test]
    fn names_of_one_row_share_its_comment_and_are_held_to_a_size() {
        let mut symbols = Vec::new();
        let text = "fn zero() {}\n// The pair.\nfn first() {} fn second() {}\n";
        assert!(collect(Path::new("a.rs"), text, &mut symbols));
        let contexts: Vec<&str> = symbols
            .iter()
            .map(|symbol| symbol.context.as_str())
            .collect();
        assert_eq!(
            contexts,
            [
                " fn zero() {}",
                "// The pair. fn first() {}",
                "// The pair. fn second() {}",
            ]
        );

        let text = "fn a() {}\n".repeat(20_000);
        let long = format!("{}.rs", "d".repeat(MOST_HELD / 20_000));
        for (path, whole) in [("a.rs", true), (long.as_str(), false)] {
            let mut symbols = Vec::new();
            assert_eq!(collect(Path::new(path), &text, &mut symbols), whole);
            assert_eq!(symbols.len(), if whole { 20_000 } else { 0 });
        }
    }

    /// A name after a nested block is in the scope the block stands in.
    #[test]
    fn a_scope_ends_with_its_block() {
        let mut symbols = Vec::new();
        assert!(collect(
            Path::new("a.rs"),
            "mod outer { mod inner { fn deep() {} } fn after() {} } fn last() {}",
            &mut symbols,
        ));
        let scope = |name: &str| {
            let found = symbols.iter().find(|symbol| symbol.name == name);
            found.map(|symbol| symbol.scope.as_str())
        };
        assert_eq!(scope("deep"), Some("outer::inner"));
        assert_eq!(scope("after"), Some("outer"));
        assert_eq!(scope("last"), Some(""));
    }

    #[test]
    fn tree_sitter_returns_a_scoped_rust_declaration_and_keeps_its_uses_out_of_retrieval() {
        let mut symbols = Vec::new();
        collect(
            Path::new("src/clock.rs"),
            "mod turn_clock { pub fn refreshTurnClock() { refreshTurnClock(); } }",
            &mut symbols,
        );
        assert!(
            symbols.iter().any(|symbol| symbol.kind == "reference"),
            "the use was not collected: {symbols:?}"
        );
        let hit: Vec<String> = retrieve(&symbols, "turn_clock refresh")
            .iter()
            .map(|symbol| symbol.row())
            .collect();
        let hit = hit.join("\n");
        assert!(
            hit.contains("function refreshTurnClock in turn_clock"),
            "{hit}"
        );
        assert!(!hit.contains("reference"), "a use was retrieved: {hit}");
    }
    #[test]
    fn a_syntax_error_is_not_promoted_to_a_guessed_symbol() {
        let mut symbols = Vec::new();
        collect(
            Path::new("broken.rs"),
            "fn not actually valid(",
            &mut symbols,
        );
        assert!(symbols.is_empty());
    }
    #[test]
    fn typescript_is_parsed_by_its_own_grammar() {
        let mut symbols = Vec::new();
        collect(
            Path::new("view.ts"),
            "export interface TurnClock { refreshTurnClock(): void }",
            &mut symbols,
        );
        assert!(retrieve(&symbols, "turn clock")
            .iter()
            .any(|symbol| symbol.row().contains("interface TurnClock")));
    }
    /// Half the words are enough, in any form of the word, and the small
    /// words of a question do not count.
    ///
    /// Red on the unfixed tree: every word had to match whole, so "where is
    /// the retry logic" found nothing.
    #[test]
    fn half_the_words_in_any_form_find_a_declaration() {
        assert_eq!(query_terms("where is the retry logic"), ["logic", "retry"]);
        for (left, right) in [
            ("retry", "retries"),
            ("encrypted", "encrypts"),
            ("throttle", "throttling"),
            ("key", "keys"),
            ("config", "configuration"),
        ] {
            assert!(same_word(left, right), "{left} and {right} are one word");
        }
        assert!(!same_word("seal", "search"));
        let mut symbols = Vec::new();
        collect(
            Path::new("src/net.rs"),
            "/// Tries again after a pause.\npub fn retry_request() {}\npub fn other() {}\n",
            &mut symbols,
        );
        let found = retrieve(&symbols, "where is the retry logic");
        assert_eq!(
            found.first().map(|symbol| symbol.name.as_str()),
            Some("retry_request"),
            "{found:?}"
        );
    }
}
