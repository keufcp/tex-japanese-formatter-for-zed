//! Markdown and MDX: only prose (mdast `Text` nodes) and frontmatter values
//! are converted. Code, math, HTML, ESM, expressions, JSX attributes and URLs
//! are left untouched.

use std::collections::HashMap;
use std::ops::Range;

use markdown::mdast::{Image, ImageReference, Node, ReferenceKind};
use markdown::message::Message;
use markdown::{Constructs, MdxExpressionKind, MdxSignal, ParseOptions};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ObjectPropertyKind};
use oxc_diagnostics::OxcDiagnostic;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};

use super::{Conversion, FormatOptions, replacement, yaml};

#[derive(Debug, Clone, Copy)]
pub enum Flavor {
    Markdown,
    Mdx,
}

fn parse_options(flavor: Flavor, text: &str) -> ParseOptions {
    let base = match flavor {
        Flavor::Markdown => Constructs::gfm(),
        Flavor::Mdx => Constructs {
            mdx_esm: true,
            mdx_expression_flow: true,
            mdx_expression_text: true,
            mdx_jsx_flow: true,
            mdx_jsx_text: true,
            ..Constructs::gfm()
        },
    };
    let constructs = match flavor {
        Flavor::Markdown => base,
        // MDX does not support raw HTML, indented code or `<url>` autolinks.
        Flavor::Mdx => Constructs {
            autolink: false,
            code_indented: false,
            html_flow: false,
            html_text: false,
            ..base
        },
    };

    ParseOptions {
        constructs: Constructs {
            math_flow: true,
            math_text: true,
            ..constructs
        },
        // ESM is only recognised when a parse function is given.
        mdx_esm_parse: matches!(flavor, Flavor::Mdx).then(|| {
            // The callback outlives `text`, so it holds a copy.
            let document = text.trim_end().to_string();
            Box::new(move |source: &str| esm_signal(source, || ends(&document, source))) as Box<_>
        }),
        // Without a parse function, an expression ends at the `}` that
        // balances the braces, even if it is inside a string or a comment.
        mdx_expression_parse: matches!(flavor, Flavor::Mdx)
            .then(|| Box::new(expression_signal) as Box<_>),
        ..ParseOptions::gfm()
    }
}

/// Whether the lines of `source` end `document`, which is trimmed at the end.
/// Only then can the ESM block not go on, as no lines are left to add.
///
/// markdown-rs passes the code without its position, so a block earlier in
/// the document may have the same text as the end of it. ESM is only at the
/// top level, so `source` is the last block only if it appears nowhere else.
/// Otherwise the block is taken to go on, and an error in it is reported at
/// the end of the document rather than where it is.
fn ends(document: &str, source: &str) -> bool {
    let source = source.trim_end();
    let end = document.len() - source.len().min(document.len());
    document.find(source) == Some(end) && (end == 0 || document[..end].ends_with(['\n', '\r']))
}

/// Parses an MDX ESM block (`import` / `export`) with a JavaScript parser.
///
/// markdown-rs calls this at each blank line. If the code ends in the middle
/// of a statement (e.g. a blank line inside an exported function), `Eof`
/// asks it to feed more lines. `at_end` tells that the block ends the
/// document, so that no lines are left to feed. It searches the document,
/// so it is only called for code with an error.
fn esm_signal(source: &str, at_end: impl FnOnce() -> bool) -> MdxSignal {
    let allocator = Allocator::default();
    let result = Parser::new(&allocator, source, SourceType::jsx()).parse();
    // Like mdx-js, only import and export declarations are allowed, so that
    // a JSX line right after an `import` line is not taken as code.
    if result.diagnostics.errors().next().is_none()
        && let Some(statement) = result
            .program
            .body
            .iter()
            .find(|statement| !statement.is_module_declaration())
    {
        return MdxSignal::Error(
            "unexpected statement in ESM: only import and export declarations are allowed"
                .to_string(),
            statement.span().start as usize,
            Box::new("tex-japanese-formatter".to_string()),
            Box::new("esm".to_string()),
        );
    }
    let Some(error) = result.diagnostics.errors().next() else {
        return MdxSignal::Ok;
    };
    signal(
        Some(error),
        source.trim_end().len(),
        0,
        Code::Esm { at_end: at_end() },
    )
}

/// Parses an MDX expression (`{...}` and the expressions of JSX attributes)
/// with a JavaScript parser.
///
/// markdown-rs calls this at each `}`. If the `}` is inside a string, a
/// comment or nested braces, `Eof` asks it to read on to the next `}`.
fn expression_signal(value: &str, kind: &MdxExpressionKind) -> MdxSignal {
    // `{...props}` in a tag is a spread, parsed as an object literal.
    //
    // Like mdx-js, markdown-rs checks whether a line in a paragraph starts a
    // flow expression, and passes a spread on a later line of an inline tag,
    // as in `本文<A\n  {...props} />`, as a plain expression. Both reject it.
    let spread = matches!(kind, MdxExpressionKind::AttributeExpression);
    // The code alone may be complete when it ends in a line comment, as in
    // `{a // c}`. It is wrapped in brackets to find such a comment.
    const BRACKETS: (&str, &str) = ("[", "]");
    if !spread && is_empty_code(value) {
        if hides_closing_brace(value, BRACKETS) {
            return hidden_closing_brace();
        }
        // Like mdx-js, an empty expression is only allowed outside tags.
        return match kind {
            MdxExpressionKind::AttributeValueExpression => {
                expression_error("Unexpected empty expression", 0)
            }
            _ => MdxSignal::Ok,
        };
    }
    let (prefix, suffix) = if spread { ("({", "})") } else { ("", "") };
    let source = format!("{prefix}{value}{suffix}");
    let allocator = Allocator::default();
    let errors = match Parser::new(&allocator, &source, SourceType::jsx()).parse_expression() {
        Ok(expression) if spread => return spread_signal(&expression, prefix.len()),
        Ok(_) if hides_closing_brace(value, BRACKETS) => return hidden_closing_brace(),
        Ok(_) => return MdxSignal::Ok,
        Err(errors) => errors,
    };
    if spread && hides_closing_brace(value, (prefix, suffix)) {
        return hidden_closing_brace();
    }
    signal(
        errors.errors().next(),
        prefix.len() + value.trim_end().len(),
        prefix.len(),
        Code::Expression {
            closing_brace: spread.then(|| prefix.len() + value.len()),
        },
    )
}

/// Checks that a spread attribute, parsed as an object literal, holds exactly
/// one spread, as mdx-js does. `prefix_len` is the length of the `({` added
/// before the code.
fn spread_signal(expression: &Expression, prefix_len: usize) -> MdxSignal {
    let Expression::ObjectExpression(object) = expression.without_parentheses() else {
        unreachable!("a spread is parsed as an object literal");
    };
    let at = |span: Span| (span.start as usize).saturating_sub(prefix_len);
    match object.properties.as_slice() {
        [] => expression_error("Unexpected empty expression", 0),
        [ObjectPropertyKind::SpreadProperty(_)] => MdxSignal::Ok,
        [ObjectPropertyKind::ObjectProperty(property), ..] => expression_error(
            "Unexpected `Property` in code: only spread elements are supported",
            at(property.span),
        ),
        [_, extra, ..] => expression_error(
            "Unexpected extra content in spread: only a single spread is supported",
            at(extra.span()),
        ),
    }
}

/// An error in an expression, `offset` bytes into its code.
fn expression_error(reason: &str, offset: usize) -> MdxSignal {
    MdxSignal::Error(
        reason.to_string(),
        offset,
        Box::new("tex-japanese-formatter".to_string()),
        Box::new("expression".to_string()),
    )
}

/// Whether the code ends in a line comment, so that the `}` after it in the
/// document is part of the comment, as in `{a // c}`. The code is wrapped
/// in `prefix` and `suffix`, and the comment hides the suffix if the code
/// only parses with a line break before it.
fn hides_closing_brace(value: &str, (prefix, suffix): (&str, &str)) -> bool {
    let parses = |source: String| {
        let allocator = Allocator::default();
        Parser::new(&allocator, &source, SourceType::jsx())
            .parse_expression()
            .is_ok()
    };
    value.contains("//")
        && !parses(format!("{prefix}{value}{suffix}"))
        && parses(format!("{prefix}{value}\n{suffix}"))
}

/// Asks markdown-rs to read on to the next `}`, as mdx-js does, when the
/// `}` is in a line comment. If there is none, markdown-rs reports this at
/// the end of the document.
fn hidden_closing_brace() -> MdxSignal {
    MdxSignal::Eof(
        "Unexpected line comment in expression: it hides the closing brace".to_string(),
        Box::new("tex-japanese-formatter".to_string()),
        Box::new("expression".to_string()),
    )
}

/// Whether the code has only whitespace and comments, as in `{/* note */}`.
fn is_empty_code(value: &str) -> bool {
    // Comments start with `/`. Other code is not parsed here, as markdown-rs
    // passes the code again at each `}` of a long expression.
    let code = value.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if !code.is_empty() && !code.starts_with('/') {
        return false;
    }
    let allocator = Allocator::default();
    let result = Parser::new(&allocator, value, SourceType::jsx()).parse();
    result.diagnostics.is_empty()
        && result.program.body.is_empty()
        && result.program.directives.is_empty()
}

/// The kind of code given to `signal`. It decides which errors mean that
/// more input is needed, because markdown-rs reads on differently after
/// `Eof`.
#[derive(Clone, Copy)]
enum Code {
    /// After `Eof`, markdown-rs adds the lines up to the next blank line and
    /// asks again. An error that is not caused by the missing input then no
    /// longer reaches the end, and is reported where it is. So any error that
    /// reaches the end asks for more input, such as text in JSX, which oxc
    /// reports as an unexpected token up to the end.
    ///
    /// At the end of the document, markdown-rs would report `Eof` at the end
    /// rather than where the error is, so every error is reported where it
    /// is.
    Esm { at_end: bool },
    /// After `Eof`, markdown-rs reads on to the next `}`, and if there is
    /// none, reports the error where it stops looking: at the end of the
    /// paragraph or the document. Like mdx-js, any error that reaches the
    /// end asks for more input, as the messages of oxc do not tell whether
    /// the code was cut short: an unterminated template literal in
    /// `` f(`a `` is reported as an unexpected token. So an error that
    /// reaches the end in complete code, as `x as any` with a label over the
    /// whole expression does, is reported there too.
    Expression {
        /// Where the `}` added after a spread (`({...props})`) is in the
        /// source. It stands for the `}` that ends the expression in the
        /// document, so an error there, as in `{...}`, is in the document
        /// too.
        closing_brace: Option<usize>,
    },
}

/// Turns the first syntax error of the parsed source into a signal for
/// markdown-rs. `content_end` is where the code ends in the source, and
/// `prefix_len` is the length of the text added before the code.
fn signal(
    error: Option<&OxcDiagnostic>,
    content_end: usize,
    prefix_len: usize,
    code: Code,
) -> MdxSignal {
    let Some(error) = error else {
        return MdxSignal::Ok;
    };
    let source_name = Box::new("tex-japanese-formatter".to_string());
    let rule_id = Box::new(
        match code {
            Code::Esm { .. } => "esm",
            Code::Expression { .. } => "expression",
        }
        .to_string(),
    );
    let spans: Vec<(usize, usize)> = error
        .labels
        .iter()
        .map(|label| {
            let start = label.offset() as usize;
            (start, start + label.len() as usize)
        })
        .collect();
    let needs_more = spans.iter().any(|&(start, end)| match code {
        Code::Esm { at_end } => !at_end && end >= content_end,
        Code::Expression { closing_brace } => closing_brace != Some(start) && end >= content_end,
    });
    if spans.is_empty() || needs_more {
        MdxSignal::Eof(error.message.to_string(), source_name, rule_id)
    } else {
        let offset = spans.iter().map(|&(start, _)| start).min().unwrap_or(0);
        MdxSignal::Error(
            error.message.to_string(),
            offset.saturating_sub(prefix_len),
            source_name,
            rule_id,
        )
    }
}

/// The stack size of the thread that parses a document.
///
/// markdown-rs recurses once per level of nesting (block quotes, emphasis,
/// JSX elements, ...), using about 300 bytes per level in release builds.
/// A stack overflow aborts the process rather than panicking, and the stack
/// of the thread that handles requests (1 MiB for the main thread on
/// Windows) overflows at a few thousand levels. 256 MiB lasts for about a
/// million levels, deeper than markdown-rs can parse in practical time: its
/// time grows with the square of the depth, and 80,000 levels take minutes.
/// Only the pages in use take memory.
///
/// Where the system counts the whole stack as committed memory, such as Linux
/// with `vm.overcommit_memory=2`, the thread may fail to start. Then a 16 MiB
/// stack is tried, which lasts for about 50,000 levels.
const PARSER_STACK_SIZES: [usize; 2] = [256 << 20, 16 << 20];

pub fn convertible_ranges(
    text: &str,
    flavor: Flavor,
    options: &FormatOptions,
) -> Result<Conversion, String> {
    // mdx-js drops a byte order mark at the start, but markdown-rs keeps it
    // and then does not take an `import` or `export` on the first line as
    // ESM. The document is parsed without it.
    let bom = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut conversion = run_on_parser_thread(&PARSER_STACK_SIZES, || {
        analyze(&text[bom..], flavor, options)
    })?;
    for range in &mut conversion.ranges {
        range.start += bom;
        range.end += bom;
    }
    Ok(conversion)
}

/// Runs `parse` on a thread with the first of `stack_sizes` that it can start
/// with.
fn run_on_parser_thread<T: Send>(
    stack_sizes: &[usize],
    parse: impl Fn() -> Result<T, String> + Sync,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let mut spawn_error = None;
        let parser = stack_sizes.iter().find_map(|&stack_size| {
            std::thread::Builder::new()
                .name("markdown-parser".to_string())
                .stack_size(stack_size)
                .spawn_scoped(scope, &parse)
                .map_err(|error| spawn_error = Some(error))
                .ok()
        });
        let parser = parser.ok_or_else(|| {
            let error = spawn_error.map_or_else(|| "no stack size".to_string(), |e| e.to_string());
            format!("failed to parse document: could not start the parser thread: {error}")
        })?;
        // markdown-rs 1.0.0 panics on some unfinished documents, such as a
        // fenced code block in a list item followed by an ordered list. A
        // panic is treated as a parse failure, so that the server keeps
        // responding.
        parser.join().unwrap_or_else(|payload| {
            Err(format!(
                "failed to parse document: the parser panicked: {}",
                panic_reason(payload.as_ref())
            ))
        })
    })
}

fn panic_reason(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn parse(
    text: &str,
    flavor: Flavor,
    frontmatter: bool,
    literal_autolinks: bool,
    images: bool,
) -> Result<Node, Message> {
    let mut options = parse_options(flavor, text);
    options.constructs.frontmatter = frontmatter;
    options.constructs.gfm_autolink_literal = literal_autolinks;
    options.constructs.label_start_image = images;
    markdown::to_mdast(text, &options)
}

/// `parse`, for the parses after the first one. markdown-rs 1.0.0 panics on
/// some documents that it parses with other constructs, so a panic is taken
/// as a failure of that parse, not of the document.
fn parse_again(
    text: &str,
    flavor: Flavor,
    frontmatter: bool,
    literal_autolinks: bool,
    images: bool,
) -> Result<Node, Message> {
    catch_panic(|| parse(text, flavor, frontmatter, literal_autolinks, images))
}

fn catch_panic(parse: impl FnOnce() -> Result<Node, Message>) -> Result<Node, Message> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse)).unwrap_or_else(|payload| {
        Err(Message {
            place: None,
            reason: format!("the parser panicked: {}", panic_reason(payload.as_ref())),
            rule_id: Box::new("panic".to_string()),
            source: Box::new("markdown-rs".to_string()),
        })
    })
}

/// Whether the frontmatter that `text` starts with is closed. Frontmatter is
/// looked for before anything else, and its closing fence is found from the
/// lines alone, so the other constructs do not change the answer. Block
/// quotes, lists and footnote definitions are turned off, as markdown-rs 1.0.0
/// mishandles them after frontmatter that is not closed. MDX is not used, so
/// JSX and expressions do not fail to parse.
fn frontmatter_closes(text: &str) -> Result<bool, Message> {
    let options = ParseOptions {
        constructs: Constructs {
            frontmatter: true,
            block_quote: false,
            list_item: false,
            gfm_footnote_definition: false,
            ..Constructs::gfm()
        },
        ..ParseOptions::default()
    };
    let tree = catch_panic(|| markdown::to_mdast(text, &options))?;
    let first = tree.children().and_then(|children| children.first());
    Ok(matches!(first, Some(Node::Yaml(_) | Node::Toml(_))))
}

fn analyze(text: &str, flavor: Flavor, options: &FormatOptions) -> Result<Conversion, String> {
    let parse = |frontmatter| {
        parse(text, flavor, frontmatter, true, true)
            .map_err(|message| format!("failed to parse document: {message}"))
    };
    let opens_frontmatter = text.starts_with("---") || text.starts_with("+++");
    let has_frontmatter = |tree: &Node| {
        let first = tree.children().and_then(|children| children.first());
        matches!(first, Some(Node::Yaml(_) | Node::Toml(_)))
    };
    // When markdown-rs 1.0.0 looks for frontmatter and finds no closing fence,
    // it takes the block quotes and lists after the opening one as paragraphs.
    // In MDX, their lines may then be taken into JSX or expressions that fail
    // to parse, and on some documents that do not end with a line ending it
    // panics. So the document is parsed again without looking for it, unless
    // the frontmatter is closed and the failure is not caused by that.
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(true)));
    let (tree, frontmatter) = match first {
        Ok(Ok(tree)) if has_frontmatter(&tree) => (tree, true),
        Ok(Ok(tree)) if !opens_frontmatter => (tree, false),
        Ok(Ok(_)) => (parse(false)?, false),
        _ if opens_frontmatter && matches!(frontmatter_closes(text), Ok(false)) => {
            (parse(false)?, false)
        }
        Ok(Err(error)) => return Err(error),
        Err(payload) => std::panic::resume_unwind(payload),
    };

    let mut ranges = Vec::new();
    let mut warnings = Vec::new();
    // Frontmatter is only at the start of the document, a child of the root.
    for node in tree.children().into_iter().flatten() {
        if let Node::Yaml(_) = node
            && let Some(range) = byte_range(node)
        {
            match frontmatter_ranges(text, range, options) {
                Ok(values) => ranges.extend(values),
                Err(warning) => warnings.push(warning),
            }
        }
    }
    let mut prose = Vec::new();
    let mut links = Vec::new();
    collect(&tree, text, &mut prose, &mut links);
    if !links.is_empty() {
        prose =
            prose_without_literal_autolinks(text, flavor, frontmatter, prose, links, &mut warnings);
    }
    if matches!(flavor, Flavor::Markdown) {
        prose = prose_outside_cut_html(text, frontmatter, &tree, prose);
    }
    ranges.extend(prose);
    Ok(Conversion { ranges, warnings })
}

/// markdown-rs 1.0.0 may end an HTML block early, or not start one, after a
/// block quote or list whose last line was tried as the head row of a table.
/// The code in a `<pre>` or `<script>` element is then taken as prose. So when
/// the document has HTML blocks, it is parsed again without tables, and the
/// HTML blocks that only that parse finds longer are taken out of the prose.
fn prose_outside_cut_html(
    text: &str,
    frontmatter: bool,
    tree: &Node,
    prose: Vec<Range<usize>>,
) -> Vec<Range<usize>> {
    let ends: HashMap<usize, usize> = html_blocks(tree, true)
        .into_iter()
        .map(|block| (block.start, block.end))
        .collect();
    if ends.is_empty() {
        return prose;
    }
    let mut options = parse_options(Flavor::Markdown, text);
    options.constructs.frontmatter = frontmatter;
    options.constructs.gfm_table = false;
    let Ok(plain) = catch_panic(|| markdown::to_mdast(text, &options)) else {
        return prose;
    };
    let mut cut: Vec<Range<usize>> = html_blocks(&plain, false)
        .into_iter()
        .filter(|block| ends.get(&block.start).is_some_and(|&end| end < block.end))
        .collect();
    cut.sort_by_key(|block| block.start);
    intersect(&prose, &complement(&cut, text.len()))
}

/// The HTML blocks of `tree`, and with `paragraphs`, the HTML that paragraphs
/// start with, which is where an HTML block that markdown-rs did not start
/// would have been.
fn html_blocks(tree: &Node, paragraphs: bool) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut stack = vec![tree];
    while let Some(node) = stack.pop() {
        match node {
            Node::Html(_) => found.extend(byte_range(node)),
            Node::Paragraph(paragraph) if paragraphs => {
                let start = byte_range(node).map(|range| range.start);
                let html = paragraph
                    .children
                    .first()
                    .filter(|child| matches!(child, Node::Html(_)));
                if let Some(html) = html.and_then(byte_range)
                    && Some(html.start) == start
                {
                    found.push(html);
                }
            }
            Node::Root(_)
            | Node::Blockquote(_)
            | Node::List(_)
            | Node::ListItem(_)
            | Node::FootnoteDefinition(_) => stack.extend(node.children().into_iter().flatten()),
            _ => {}
        }
    }
    found
}

/// A GFM literal autolink runs up to whitespace, so it takes in what is
/// written right after the URL: prose, as in `（https://a.example）を参照、`,
/// but also code, math, links and MDX expressions, as in
/// ``（https://a.example）は`、` ``. Its tail is taken as prose (see
/// `literal_autolink_tail`), but such constructs in it are not prose to the
/// writer, nor to a renderer without literal autolinks, such as mdx-js
/// without remark-gfm.
///
/// So, when a link may take in such constructs, the document is parsed again
/// without literal autolinks, and only what both parses take as prose is
/// converted. If the second parse fails, how the paragraph or other block
/// such a link is in is parsed without it is unknown, so the whole block is
/// left unconverted, with a warning. This includes links in the labels of
/// references and the alt text of images, which are not converted but may
/// take in what makes the second parse fail.
fn prose_without_literal_autolinks(
    text: &str,
    flavor: Flavor,
    frontmatter: bool,
    prose: Vec<Range<usize>>,
    links: Vec<LiteralAutolink>,
    warnings: &mut Vec<String>,
) -> Vec<Range<usize>> {
    let tree = match parse_again(text, flavor, frontmatter, false, true) {
        Ok(tree) => tree,
        Err(message) => {
            let parse_without_images = || parse_again(text, flavor, frontmatter, true, false);
            return prose_outside_links(
                text,
                prose,
                links,
                &message,
                parse_without_images,
                warnings,
            );
        }
    };
    let mut plain = Vec::new();
    collect(&tree, text, &mut plain, &mut Vec::new());
    let tails = links.into_iter().filter_map(|link| link.tail);
    let mut prose: Vec<Range<usize>> = prose.into_iter().chain(tails).collect();
    prose.sort_by_key(|range| range.start);
    intersect(&prose, &plain)
}

/// The prose outside the blocks with `links`, for a document that cannot be
/// parsed without literal autolinks (`message`). A warning lists the lines of
/// the blocks that have text to convert.
///
/// For images whose alt text may hold a link, `parse_without_images` is
/// called to find out (see `links_in_alt_text`). If it fails, they are taken
/// to hold one, with a warning.
fn prose_outside_links(
    text: &str,
    prose: Vec<Range<usize>>,
    mut links: Vec<LiteralAutolink>,
    message: &Message,
    parse_without_images: impl FnOnce() -> Result<Node, Message>,
    warnings: &mut Vec<String>,
) -> Vec<Range<usize>> {
    let mut unchecked = None;
    if links.iter().any(|link| link.in_alt_text) {
        match parse_without_images() {
            Ok(tree) => links = links_in_alt_text(text, links, &tree),
            Err(error) => unchecked = Some(error),
        }
    }
    // The links, and so their blocks, are in document order, so each list
    // below is walked once rather than searched for each link.
    let mut blocks: Vec<Range<usize>> = links.iter().map(|link| link.block.clone()).collect();
    blocks.dedup();
    let converts = |range: &Range<usize>| {
        text[range.clone()]
            .chars()
            .any(|c| replacement(c).is_some())
    };
    // Whether each block has text to convert, in a tail or elsewhere, and
    // whether it has an image whose alt text was not checked.
    let mut converted = vec![false; blocks.len()];
    let mut unchecked_images = vec![false; blocks.len()];
    let mut index = 0;
    for link in &links {
        while blocks[index] != link.block {
            index += 1;
        }
        converted[index] |= link.tail.as_ref().is_some_and(converts);
        unchecked_images[index] |= link.in_alt_text;
    }
    let mut index = 0;
    for overlap in intersect(&prose, &blocks) {
        while blocks[index].end <= overlap.start {
            index += 1;
        }
        converted[index] |= converts(&overlap);
    }
    let mut lines = Vec::new();
    let mut image_lines = Vec::new();
    let (mut counted, mut breaks) = (0, 0);
    for (index, block) in blocks.iter().enumerate().filter(|&(i, _)| converted[i]) {
        breaks += line_breaks(&text[counted..block.start]);
        counted = block.start;
        lines.push(breaks + 1);
        if unchecked_images[index] {
            image_lines.push(breaks + 1);
        }
    }
    if !lines.is_empty() {
        warnings.push(format!(
            "left the paragraphs with URLs without `<>` unconverted at {}, \
             could not parse the document without literal autolinks: {message}",
            describe_lines(lines)
        ));
    }
    if let Some(error) = unchecked
        && !image_lines.is_empty()
    {
        warnings.push(format!(
            "took the images with `` ` ``, `$`, `[`, `]` or `{{` in their alt text to have \
             URLs without `<>` at {}, could not parse the document without images: {error}",
            describe_lines(image_lines)
        ));
    }
    intersect(&prose, &complement(&blocks, text.len()))
}

/// `line 1` or `lines 1, 3`. Table cells on the same line are one line.
fn describe_lines(mut lines: Vec<usize>) -> String {
    lines.dedup();
    let label = if lines.len() == 1 { "line" } else { "lines" };
    let lines: Vec<String> = lines.iter().map(usize::to_string).collect();
    format!("{label} {}", lines.join(", "))
}

/// markdown-rs keeps the alt text of an image only as a string, so a literal
/// autolink in it is not in the tree, and `links` only has the images whose
/// alt text may hold one. To find out, `without_images` is the document
/// parsed without images: `![alt](url)` is then `!` and a link with the alt
/// text as its children. Only the text inside blocks is parsed differently,
/// so the blocks stay the same.
///
/// Returns `links` without the images that hold none.
fn links_in_alt_text(
    text: &str,
    links: Vec<LiteralAutolink>,
    without_images: &Node,
) -> Vec<LiteralAutolink> {
    let mut found = Vec::new();
    collect(without_images, text, &mut Vec::new(), &mut found);
    // Both lists are in document order.
    let mut found = found.iter().map(|link| link.range.start).peekable();
    links
        .into_iter()
        .filter(|link| {
            if !link.in_alt_text {
                return true;
            }
            while found.next_if(|&start| start < link.range.start).is_some() {}
            found.peek().is_some_and(|start| link.range.contains(start))
        })
        .collect()
}

/// The parts of `0..len` that none of `ranges`, sorted by start, covers.
fn complement(ranges: &[Range<usize>], len: usize) -> Vec<Range<usize>> {
    let mut gaps = Vec::new();
    let mut start = 0;
    for range in ranges {
        if start < range.start {
            gaps.push(start..range.start);
        }
        start = start.max(range.end);
    }
    if start < len {
        gaps.push(start..len);
    }
    gaps
}

/// The overlaps of two lists of ranges, each sorted and not overlapping.
fn intersect(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut overlaps = Vec::new();
    let (mut i, mut j) = (0, 0);
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        let overlap = x.start.max(y.start)..x.end.min(y.end);
        if !overlap.is_empty() {
            overlaps.push(overlap);
        }
        if x.end <= y.end {
            i += 1;
        } else {
            j += 1;
        }
    }
    overlaps
}

fn byte_range(node: &Node) -> Option<Range<usize>> {
    node.position()
        .map(|position| position.start.offset..position.end.offset)
}

/// `<https://...>` and GFM literal autolinks show the URL itself as text.
/// Unlike `[text](url)`, their source does not start with `[`.
fn is_autolink(node: &Node, text: &str) -> bool {
    byte_range(node).is_some_and(|range| !text[range].starts_with('['))
}

/// A GFM literal autolink, such as `https://a.example`, runs up to
/// whitespace, so prose written right after the URL, as in
/// `（https://a.example）を参照、`, is part of it. The link is taken to end
/// before its first non-ASCII character, and the rest, its tail, is prose. A
/// URL may hold non-ASCII characters, as in
/// `https://a.example/wiki/句読点`, but hardly ever `、` or `。`.
///
/// Returns the tail, empty if there is none, and whether the link may take
/// in constructs other than prose, which `prose_without_literal_autolinks`
/// takes out. Such constructs start or end with one of `CONSTRUCT_MARKS`.
///
/// `<https://...>` ends at the `>`, so it is left as it is.
fn literal_autolink_tail(range: &Range<usize>, text: &str) -> Option<(Range<usize>, bool)> {
    let source = &text[range.clone()];
    if source.starts_with('<') {
        return None;
    }
    let start = source.find(|c: char| !c.is_ascii()).unwrap_or(source.len());
    let constructs = source.contains(CONSTRUCT_MARKS);
    Some((range.start + start..range.end, constructs))
}

/// The characters that code, math, links and MDX expressions start or end
/// with.
const CONSTRUCT_MARKS: [char; 5] = ['`', '$', '[', ']', '{'];

/// HTML elements whose content is code rather than prose.
const CODE_ELEMENTS: [&str; 6] = ["code", "kbd", "samp", "pre", "script", "style"];

fn is_code_element(name: &str) -> bool {
    CODE_ELEMENTS.contains(&name)
}

/// For an inline HTML tag such as `<code class="x">` or `</code>`, returns
/// the lowercase tag name and whether it is a closing tag. Comments and other
/// HTML, including whole HTML blocks such as `<pre>x</pre>`, return `None`.
///
/// Browsers ignore the `/` at the end of a tag, so `<code/>` opens a `code`
/// element as `<code>` does. Only void elements such as `<br/>` have no
/// content, and none of them is a code element.
fn html_tag(html: &str) -> Option<(String, bool)> {
    let inner = html.strip_prefix('<')?.strip_suffix('>')?;
    if has_unquoted_angle_bracket(inner) {
        return None;
    }
    let inner = inner.strip_suffix('/').unwrap_or(inner);
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    // CommonMark tag names are `[A-Za-z][A-Za-z0-9-]*`, so `code-note` is
    // not `code`.
    let name: String = inner
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if name.is_empty() {
        return None;
    }
    Some((name.to_ascii_lowercase(), closing))
}

/// Whether `<` or `>` appears outside quoted attribute values, i.e. the HTML
/// is more than a single tag.
fn has_unquoted_angle_bracket(inner: &str) -> bool {
    let mut quote = None;
    for c in inner.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '<' || c == '>' => return true,
            None => {}
        }
    }
    false
}

/// A GFM literal autolink that may take in constructs other than prose (see
/// `literal_autolink_tail`).
struct LiteralAutolink {
    /// The link, or the image whose alt text may hold it.
    range: Range<usize>,
    /// `None` in the label of a reference or the alt text of an image, which
    /// are not prose.
    tail: Option<Range<usize>>,
    /// The paragraph, heading, table cell or other block the link is in.
    block: Range<usize>,
    /// Whether the link may be in the alt text of the image at `range`.
    /// Whether it is, is only found out if needed (see `links_in_alt_text`).
    in_alt_text: bool,
}

/// Nodes whose text is not prose, though literal autolinks in it are still
/// collected. In `[label]` and `[label][]` the text is also the label that
/// must match the definition, so converting it would break the link. In MDX,
/// `<code>`, `<kbd>`, ... are elements whose content is code.
fn holds_no_prose(node: &Node) -> bool {
    match node {
        Node::LinkReference(reference) => matches!(
            reference.reference_kind,
            ReferenceKind::Shortcut | ReferenceKind::Collapsed
        ),
        Node::MdxJsxTextElement(element) => element.name.as_deref().is_some_and(is_code_element),
        Node::MdxJsxFlowElement(element) => element.name.as_deref().is_some_and(is_code_element),
        _ => false,
    }
}

/// Inline nodes, which are inside the same block as their parent.
fn is_inline(node: &Node) -> bool {
    matches!(
        node,
        Node::Emphasis(_)
            | Node::Strong(_)
            | Node::Delete(_)
            | Node::Link(_)
            | Node::LinkReference(_)
            | Node::MdxJsxTextElement(_)
    )
}

/// Collects the ranges of prose in the tree into `ranges`, and the literal
/// autolinks that may take in other constructs into `links`, also those that
/// are not in prose, such as in the label of a reference. The tree is
/// walked with a stack of its own instead of recursion, so that deep nesting
/// does not use up the call stack.
///
/// In Markdown, inline HTML is not a tree: `<code>a</code>` is three
/// siblings. Siblings from the opening to the closing tag of a code element
/// are not prose. An opening tag without a closing tag among the later siblings
/// is ignored, so that a missing or misplaced closing tag does not hide the
/// rest of the text.
///
/// Tags are matched by name only. With misnested tags such as
/// `<kbd><code></kbd>c</code>`, browsers close `code` at `</kbd>` and open it
/// again before `c`, but `c` is converted here: such HTML is invalid, and
/// following how browsers rebuild it is not worth the complexity.
fn collect(
    root: &Node,
    text: &str,
    ranges: &mut Vec<Range<usize>>,
    links: &mut Vec<LiteralAutolink>,
) {
    // Each entry is a list of siblings, the closing tags of code elements
    // among them, the index of the next one to visit, the range of the block
    // they are in, and whether they are prose.
    let mut stack = vec![(
        std::slice::from_ref(root),
        HashMap::new(),
        0,
        0..text.len(),
        true,
    )];
    while let Some(top) = stack.last_mut() {
        let (siblings, closes, index, block, prose) = top;
        let (block, prose) = (block.clone(), *prose);
        let Some(node) = siblings.get(*index) else {
            stack.pop();
            continue;
        };
        if let Some(&close) = closes.get(index) {
            // The content of a code element is not prose, but literal
            // autolinks there are still collected.
            let siblings: &[Node] = siblings;
            let content = &siblings[*index + 1..close];
            *index = close + 1;
            stack.push((content, HashMap::new(), 0, block, false));
            continue;
        }
        *index += 1;
        let found = if prose { Some(&mut *ranges) } else { None };
        if let Some(children) = visit(node, text, &block, found, links) {
            let block = match byte_range(node) {
                Some(range) if !is_inline(node) => range,
                _ => block,
            };
            let prose = prose && !holds_no_prose(node);
            stack.push((children, code_closes(children), 0, block, prose));
        }
    }
}

/// Maps the index of each opening tag of a code element among `siblings` to
/// the index of its closing tag. Tags are matched by name, nested ones
/// included, in one pass so that many unclosed tags do not take quadratic
/// time.
fn code_closes(siblings: &[Node]) -> HashMap<usize, usize> {
    let mut closes = HashMap::new();
    // The unclosed opening tags of each code element, innermost last.
    let mut open: [Vec<usize>; CODE_ELEMENTS.len()] = Default::default();
    for (index, sibling) in siblings.iter().enumerate() {
        let Some((element, closing)) = code_tag(sibling) else {
            continue;
        };
        if !closing {
            open[element].push(index);
        } else if let Some(opening) = open[element].pop() {
            closes.insert(opening, index);
        }
    }
    closes
}

/// The index of the element in `CODE_ELEMENTS` and whether it is a closing
/// tag, for an HTML node that is a single tag of a code element.
fn code_tag(node: &Node) -> Option<(usize, bool)> {
    let Node::Html(html) = node else {
        return None;
    };
    let (name, closing) = html_tag(&html.value)?;
    let element = CODE_ELEMENTS.iter().position(|&code| code == name)?;
    Some((element, closing))
}

/// Adds the range of a text node or the tail of a literal autolink to
/// `ranges`, or the link to `links` if it may take in other constructs, and
/// returns the children to visit next. `block` is the range of the block the
/// node is in. `ranges` is `None` where the node is not prose, as in the
/// label of a reference, but links there are still added.
fn visit<'a>(
    node: &'a Node,
    text: &str,
    block: &Range<usize>,
    ranges: Option<&mut Vec<Range<usize>>>,
    links: &mut Vec<LiteralAutolink>,
) -> Option<&'a [Node]> {
    let prose = ranges.is_some();
    match node {
        Node::Text(_) => {
            if let Some(ranges) = ranges {
                ranges.extend(byte_range(node));
            }
            None
        }
        // Handled in `convertible_ranges`.
        Node::Yaml(_) => None,
        Node::Link(_) if is_autolink(node, text) => {
            let range = byte_range(node)?;
            match (literal_autolink_tail(&range, text), ranges) {
                (Some((tail, true)), _) => links.push(LiteralAutolink {
                    range,
                    tail: prose.then_some(tail),
                    block: block.clone(),
                    in_alt_text: false,
                }),
                (Some((tail, false)), Some(ranges)) if !tail.is_empty() => ranges.push(tail),
                _ => {}
            }
            None
        }
        // Alt text is not prose, but a literal autolink in it may take in
        // other constructs. markdown-rs keeps alt text only as a string, in
        // which the text of such a link stays as it is. So without
        // `CONSTRUCT_MARKS` in it, there is none.
        Node::Image(Image { alt, .. }) | Node::ImageReference(ImageReference { alt, .. }) => {
            if alt.contains(CONSTRUCT_MARKS)
                && let Some(range) = byte_range(node)
            {
                links.push(LiteralAutolink {
                    range,
                    tail: None,
                    block: block.clone(),
                    in_alt_text: true,
                });
            }
            None
        }
        // Leaves that are not prose.
        Node::Code(_)
        | Node::InlineCode(_)
        | Node::Math(_)
        | Node::InlineMath(_)
        | Node::Html(_)
        | Node::MdxjsEsm(_)
        | Node::MdxFlowExpression(_)
        | Node::MdxTextExpression(_)
        | Node::Toml(_)
        | Node::Definition(_)
        | Node::FootnoteReference(_)
        | Node::Break(_)
        | Node::ThematicBreak(_) => None,
        _ => node.children().map(Vec::as_slice),
    }
}

/// `range` covers the whole frontmatter including both `---` fences.
/// If the frontmatter is not valid YAML, returns a warning to report.
fn frontmatter_ranges(
    text: &str,
    range: Range<usize>,
    options: &FormatOptions,
) -> Result<Vec<Range<usize>>, String> {
    // Lines may end with `\r\n`, `\n` or a lone `\r`.
    let block = &text[range.clone()];
    let Some((first_break, break_len)) = yaml::line_break(block) else {
        return Ok(Vec::new());
    };
    let body_start = range.start + first_break + break_len;
    let body_end = text[..range.end]
        .rfind(['\r', '\n'])
        .map(|index| index + 1)
        .unwrap_or(range.end)
        .max(body_start);

    match yaml::value_ranges(
        &text[body_start..body_end],
        options.frontmatter_exclude_keys,
    ) {
        Ok(values) => Ok(values
            .into_iter()
            .map(|value| value.start + body_start..value.end + body_start)
            .collect()),
        Err(error) => {
            // `error.line` counts from the first line of the YAML.
            let line = line_breaks(&text[..body_start]) + error.line;
            Err(format!(
                "left the frontmatter unconverted, invalid YAML at line {line}: {}",
                error.message
            ))
        }
    }
}

/// The number of line breaks, counting `\r\n` as one.
fn line_breaks(text: &str) -> usize {
    text.matches('\n').count() + text.matches('\r').count() - text.matches("\r\n").count()
}

#[cfg(test)]
mod tests {
    use super::run_on_parser_thread;
    use crate::format::format;

    fn md(text: &str) -> String {
        format("markdown", text, &[]).unwrap()
    }

    fn mdx(text: &str) -> String {
        format("mdx", text, &[]).unwrap()
    }

    #[test]
    fn converts_prose() {
        let input = "# 見出し、です。\n\n本文、*強調、*と**太字。**\n\n- 項目、1\n> 引用、です。\n";
        let expected =
            "# 見出し，です．\n\n本文，*強調，*と**太字．**\n\n- 項目，1\n> 引用，です．\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn keeps_code() {
        let input = "本文、`コード、`です。\n\n```js\nconst s = \"、。\";\n```\n\n~~~\n、\n~~~\n";
        let expected =
            "本文，`コード、`です．\n\n```js\nconst s = \"、。\";\n```\n\n~~~\n、\n~~~\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn keeps_indented_code_in_markdown() {
        let input = "本文、です。\n\n    コード、です。\n";
        assert_eq!(md(input), "本文，です．\n\n    コード、です。\n");
    }

    #[test]
    fn keeps_math() {
        let input = "式$a、b$と、\n\n$$\nf(x)、g(x)\n$$\n";
        let expected = "式$a、b$と，\n\n$$\nf(x)、g(x)\n$$\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn links_convert_text_but_not_urls() {
        let input = "[リンク、です](https://例え.jp/a、b \"題、\")と<https://a.example/、>と https://a.example/、x。\n";
        // A GFM literal autolink runs up to whitespace, but `、x。` is prose.
        let expected = "[リンク，です](https://例え.jp/a、b \"題、\")と<https://a.example/、>と https://a.example/，x．\n";
        assert_eq!(md(input), expected);
    }

    #[test]
    fn prose_right_after_literal_autolinks_is_converted() {
        for (input, expected) in [
            (
                "詳細は公式サイト（https://a.example）を参照、次に進む。\n",
                "詳細は公式サイト（https://a.example）を参照，次に進む．\n",
            ),
            (
                "詳細は https://a.example/、を参照。\n",
                "詳細は https://a.example/，を参照．\n",
            ),
            ("www.a.example、です。\n", "www.a.example，です．\n"),
            (
                "https://a.example/wiki/句読点、を参照。\n",
                "https://a.example/wiki/句読点，を参照．\n",
            ),
            // The ASCII part of the link is left as it is.
            (
                "https://a.example/a?q=1,2.、です。\n",
                "https://a.example/a?q=1,2.，です．\n",
            ),
        ] {
            assert_eq!(md(input), expected, "{input}");
            assert_eq!(mdx(input), expected, "{input}");
        }
    }

    #[test]
    fn constructs_right_after_literal_autolinks_are_kept() {
        // A literal autolink takes them in up to whitespace, but they are not
        // prose without literal autolinks.
        for input in [
            "公式（https://a.example）は`、`です。\n",
            "公式（https://a.example）は$a、b$です。\n",
            "公式（https://a.example）は![図、](a.png)です。\n",
            "公式（https://a.example）は[参照、]です。\n\n[参照、]: https://b.example\n",
            "公式（https://a.example）は[^注、]です。\n\n[^注、]: 注釈\n",
            // Also when the link is all ASCII and ends inside the construct.
            "https://a.example/`a 、`です。\n",
            "[参照、 https://a.example/]です。\n\n[参照、 https://a.example/]: https://b.example\n",
        ] {
            let expected = input.replacen("です。", "です．", 1);
            assert_eq!(md(input), expected, "{input}");
        }
        // The text of a link is converted, but not its URL.
        let input = "公式（https://a.example）は[リンク、](https://b.example/、)です。\n";
        let expected = "公式（https://a.example）は[リンク，](https://b.example/、)です．\n";
        assert_eq!(md(input), expected);
        assert_eq!(
            mdx("公式（https://a.example）は{'、'}です。\n"),
            "公式（https://a.example）は{'、'}です．\n"
        );
        // Without literal autolinks, `{` starts an expression that does not
        // end, so the tail of the link is left as it is. Others are converted.
        assert_eq!(
            mdx("公式（https://a.example/{a、）です。\n\n本文、https://a.example/、です。\n"),
            "公式（https://a.example/{a、）です。\n\n本文，https://a.example/，です．\n"
        );
    }

    #[test]
    fn intersect() {
        assert_eq!(
            super::intersect(&[0..5, 7..9, 12..20], &[3..8, 8..13, 15..16, 25..30]),
            vec![3..5, 7..8, 8..9, 12..13, 15..16]
        );
        assert_eq!(super::intersect(&[0..5], &[]), vec![]);
    }

    #[test]
    fn keeps_image_alt_and_definitions() {
        let input = "![図、1](a.png)\n\n[参照、]: https://a.example/、\n\n本文、[参照、]です。\n";
        let expected =
            "![図、1](a.png)\n\n[参照、]: https://a.example/、\n\n本文，[参照、]です．\n";
        assert_eq!(md(input), expected);
    }

    #[test]
    fn reference_labels_are_untouched() {
        // Shortcut and collapsed references use their text as the label.
        let input = "[参照、]と[参照、][]と[文字、][参照、]。\n\n[参照、]: https://b.example\n";
        // Only the text of a full reference is converted.
        let expected = "[参照、]と[参照、][]と[文字，][参照、]．\n\n[参照、]: https://b.example\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn keeps_html_in_markdown() {
        let input = "<div title=\"、\">\n、\n</div>\n\n本文<span>、</span>。\n";
        let expected = "<div title=\"、\">\n、\n</div>\n\n本文<span>，</span>．\n";
        assert_eq!(md(input), expected);
    }

    #[test]
    fn keeps_inline_code_elements_in_markdown() {
        let input = concat!(
            "本文<code>a、b</code>です。\n\n",
            "<kbd>、</kbd>と<script>a、</script>と<CODE class=\"x\">、</CODE>。\n\n",
            "<code>x<b>、</b>y</code>後、\n\n",
            "改行<br/>、と<span>、</span>。\n",
        );
        let expected = concat!(
            "本文<code>a、b</code>です．\n\n",
            "<kbd>、</kbd>と<script>a、</script>と<CODE class=\"x\">、</CODE>．\n\n",
            "<code>x<b>、</b>y</code>後，\n\n",
            "改行<br/>，と<span>，</span>．\n",
        );
        assert_eq!(md(input), expected);
    }

    #[test]
    fn keeps_code_elements_in_mdx() {
        let input = concat!(
            "本文<code>a、b</code>です。\n\n",
            "<pre>\n  a、b\n</pre>\n\n",
            "<Code>部品、</Code>と<kbd>、</kbd>。\n",
        );
        // `Code` is a component, not the HTML element, so its text is prose.
        let expected = concat!(
            "本文<code>a、b</code>です．\n\n",
            "<pre>\n  a、b\n</pre>\n\n",
            "<Code>部品，</Code>と<kbd>、</kbd>．\n",
        );
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn html_tag_names() {
        use super::html_tag;
        assert_eq!(html_tag("<code>"), Some(("code".into(), false)));
        assert_eq!(html_tag("</CODE>"), Some(("code".into(), true)));
        assert_eq!(html_tag("<code class=\"x\">"), Some(("code".into(), false)));
        assert_eq!(html_tag("<br/>"), Some(("br".into(), false)));
        assert_eq!(html_tag("<code/>"), Some(("code".into(), false)));
        assert_eq!(html_tag("<!-- c -->"), None);
        assert_eq!(html_tag("<code-note>"), Some(("code-note".into(), false)));
        assert_eq!(
            html_tag("<code title=\"a>b\" data-x='<'>"),
            Some(("code".into(), false))
        );
        assert_eq!(html_tag("<pre>x</pre>"), None);
        assert_eq!(html_tag("<script>\nlet a = 1;\n</script>"), None);
    }

    #[test]
    fn code_html_blocks_do_not_hide_later_text() {
        let input = concat!(
            "<pre>x、</pre>\n\n",
            "本文、です。\n\n",
            "<pre><code>x、</code></pre>\n\n",
            "<script>\nlet a = '、';\n</script>\n\n",
            "> <pre>x</pre>\n>\n> 引用、です。\n\n",
            "- <pre>x</pre>\n\n  項目、です。\n\n",
            "外、\n",
        );
        let expected = concat!(
            "<pre>x、</pre>\n\n",
            "本文，です．\n\n",
            "<pre><code>x、</code></pre>\n\n",
            "<script>\nlet a = '、';\n</script>\n\n",
            "> <pre>x</pre>\n>\n> 引用，です．\n\n",
            "- <pre>x</pre>\n\n  項目，です．\n\n",
            "外，\n",
        );
        assert_eq!(md(input), expected);
    }

    #[test]
    fn unclosed_code_elements_do_not_hide_later_text() {
        // The closing tag is in a later paragraph, is missing, or is inside
        // emphasis: none of them is a sibling of the opening tag.
        assert_eq!(
            md("<code>\n\n例、</code>\n\n後半、です。\n"),
            "<code>\n\n例，</code>\n\n後半，です．\n"
        );
        assert_eq!(md("<kbd>\n\n本文、です。\n"), "<kbd>\n\n本文，です．\n");
        assert_eq!(
            md("<code>a *b、</code>* c、\n"),
            "<code>a *b，</code>* c，\n"
        );
        assert_eq!(md("前、</code>後、\n"), "前，</code>後，\n");
    }

    #[test]
    fn code_elements_are_matched_by_name_and_depth() {
        let input = concat!(
            "<code>a、<code>b、</code>c、</code>後、\n\n",
            // At the start of a line, `<pre` would begin an HTML block.
            "前<pre>a、<code>b、</code>c、</pre>後、\n\n",
            "<code>\n\n</code>\n\n本文、\n",
        );
        let expected = concat!(
            "<code>a、<code>b、</code>c、</code>後，\n\n",
            "前<pre>a、<code>b、</code>c、</pre>後，\n\n",
            "<code>\n\n</code>\n\n本文，\n",
        );
        assert_eq!(md(input), expected);
    }

    #[test]
    fn code_elements_overlapping_others_are_matched_by_name() {
        // `</kbd>` closes a tag that is skipped with the `<code>` element.
        assert_eq!(
            md("前<code>a、<kbd>b、</code>c、</kbd>後、\n"),
            "前<code>a、<kbd>b、</code>c，</kbd>後，\n"
        );
    }

    #[test]
    fn misnested_code_elements_are_matched_by_name_only() {
        // Browsers show `c、` in a `code` element opened again after
        // `</kbd>`, but it is converted, as `collect` explains.
        assert_eq!(
            md("前<kbd>a、<code>b、</kbd>c、</code>後、\n"),
            "前<kbd>a、<code>b、</kbd>c，</code>後，\n"
        );
    }

    #[test]
    fn self_closing_code_tags_open_code_elements() {
        // Browsers show `a、` inside the `code` element.
        assert_eq!(
            md("本文<code/>a、</code>後、\n"),
            "本文<code/>a、</code>後，\n"
        );
        assert_eq!(
            md("本文<code />a、</code>後、\n"),
            "本文<code />a、</code>後，\n"
        );
        // Without a closing tag, the rest is converted as with `<code>`.
        assert_eq!(md("本文<code/>a、\n"), "本文<code/>a，\n");
    }

    #[test]
    fn many_unclosed_code_elements_take_linear_time() {
        // Matching each opening tag by scanning the later siblings took
        // seconds here, and minutes in debug builds.
        let unclosed = "前<code>".repeat(20_000);
        assert_eq!(
            md(&format!("{unclosed}<code>a、</code>本文、\n")),
            format!("{unclosed}<code>a、</code>本文，\n")
        );
    }

    #[test]
    fn custom_elements_are_not_code_elements() {
        assert_eq!(
            md("前<code-note>注意、です。</code-note>後、\n"),
            "前<code-note>注意，です．</code-note>後，\n"
        );
    }

    #[test]
    fn tables_and_footnotes() {
        let input = "| 見出し、 | b |\n| --- | --- |\n| セル、 | `、` |\n\n注釈[^1]。\n\n[^1]: 脚注、です。\n";
        let expected = "| 見出し， | b |\n| --- | --- |\n| セル， | `、` |\n\n注釈[^1]．\n\n[^1]: 脚注，です．\n";
        assert_eq!(md(input), expected);
    }

    #[test]
    fn mdx_keeps_esm_expressions_and_attributes() {
        let input = concat!(
            "import { Callout } from './callout、.js'\n",
            "export const meta = { title: '題、' }\n",
            "\n",
            "本文、{'式、'}です。\n",
            "\n",
            "{/* コメント、 */}\n",
            "\n",
            "<Callout title=\"概要、\" note={'、'}>\n",
            "  中身、です。\n",
            "</Callout>\n",
            "\n",
            "文中<Tag value=\"、\">タグ、</Tag>です。\n",
        );
        let expected = concat!(
            "import { Callout } from './callout、.js'\n",
            "export const meta = { title: '題、' }\n",
            "\n",
            "本文，{'式、'}です．\n",
            "\n",
            "{/* コメント、 */}\n",
            "\n",
            "<Callout title=\"概要、\" note={'、'}>\n",
            "  中身，です．\n",
            "</Callout>\n",
            "\n",
            "文中<Tag value=\"、\">タグ，</Tag>です．\n",
        );
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn mdx_esm_spanning_blank_lines() {
        let input = concat!(
            "export function f() {\n",
            "  const a = '、'\n",
            "\n",
            "  return `${a}。`\n",
            "}\n",
            "\n",
            "本文、です。\n",
            "\n",
            "import x from \"、\" // 注、\n",
            "\n",
            "後半、\n",
        );
        let expected = concat!(
            "export function f() {\n",
            "  const a = '、'\n",
            "\n",
            "  return `${a}。`\n",
            "}\n",
            "\n",
            "本文，です．\n",
            "\n",
            "import x from \"、\" // 注、\n",
            "\n",
            "後半，\n",
        );
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn markdown_treats_import_lines_as_prose() {
        assert_eq!(md("import は、です。\n"), "import は，です．\n");
    }

    #[test]
    fn esm_signals() {
        use super::esm_signal;
        use markdown::MdxSignal;

        let kind = |source: &str| match esm_signal(source, || false) {
            MdxSignal::Ok => "ok",
            MdxSignal::Eof(..) => "eof",
            MdxSignal::Error(..) => "error",
        };

        for source in [
            "import a from 'b'",
            "export const a = { b: [1, (2)] }",
            "export const s = `x${ {a: 1}.a }y`",
            "export const s = '}' // {\n",
            "export const s = /* { */ 1",
            "export const a = <div>it's</div>",
            "export const re = /'/",
            "export const re = /`/g",
            "export const re = /[{(]/",
            "export const re = /\\//",
            "export const a = (4) / 2 / (1)",
            "export const a = b / 2, c = '/'",
            "export function f(x) {\n  return /{/.test(x)\n}",
            "export const G = ({s}) => <div>{s.map((x) => <img src={x} />)}</div>",
            "export const L = () => <li>https://a.example</li>",
            "export const A = () => <p>(注</p>",
        ] {
            assert_eq!(kind(source), "ok", "{source}");
        }

        // Incomplete code: more lines are needed.
        for source in [
            "export function f() {\n",
            "export const s = `abc",
            "export const s = /* abc",
            "export const f = (a) => a.match(/[}]/) && {\n",
            // Text in JSX, reported as an unexpected token up to the end.
            "export const A = <div>text\n",
            "export const N = () => (\n  <aside>\n    古い情報。\n",
        ] {
            assert_eq!(kind(source), "eof", "{source}");
        }

        // Invalid code before the end.
        assert_eq!(kind("export const = 1\nexport const a = 2"), "error");
        // The missing semicolon is reported right after `1`.
        assert_eq!(kind("export const a = 1 2"), "error");

        // Statements other than import and export declarations.
        for source in [
            "import a from 'a'\n<A>中、</A>",
            "export const a = 1\nconsole.log(a)",
            "export const a = 1\nconst b = 2",
            "import a from 'a';\n;",
        ] {
            assert_eq!(kind(source), "error", "{source}");
        }
        // Comments are not statements.
        assert_eq!(kind("import a from 'a' // 注\n/* 注 */"), "ok");
    }

    #[test]
    fn mdx_jsx_after_import_is_reported() {
        assert!(format("mdx", "import a from 'a'\n<A>中、</A>\n", &[]).is_err());
        // With a blank line, the JSX is content.
        assert_eq!(
            mdx("import a from 'a'\n\n<A>中、</A>\n"),
            "import a from 'a'\n\n<A>中，</A>\n"
        );
    }

    #[test]
    fn mdx_expressions_with_braces_in_strings_and_comments() {
        // A `}` or `{` in a string or a comment does not end the expression.
        let input = concat!(
            "本文{'}、'}です。\n\n",
            "本文{/* } 、 */}です。\n\n",
            "{'{'}\n\n",
            "<A b={\"}、\"} c={`{、`} {...{d: '}、'}} {...{e: {f: [1]}}} />本文、\n\n",
            "{/* 注、 */}\n\n",
            "{`、${ {a: '}'}.a }`}後、\n\n",
            "本文{/[}、]/.test(x)}と{a / 2}です。\n\n",
            "本文{{ 'a}、': 1, \"b}\": 2 }['a}、']}です。\n\n",
            "本文{f(`}、`)}と{String.raw(`a{b}`)}です。\n\n",
            "<A b={[`}、`]} c={dedent(`\n  function f() {\n    return 1\n  }\n`)} />本文、\n",
        );
        let expected = concat!(
            "本文{'}、'}です．\n\n",
            "本文{/* } 、 */}です．\n\n",
            "{'{'}\n\n",
            "<A b={\"}、\"} c={`{、`} {...{d: '}、'}} {...{e: {f: [1]}}} />本文，\n\n",
            "{/* 注、 */}\n\n",
            "{`、${ {a: '}'}.a }`}後，\n\n",
            "本文{/[}、]/.test(x)}と{a / 2}です．\n\n",
            "本文{{ 'a}、': 1, \"b}\": 2 }['a}、']}です．\n\n",
            "本文{f(`}、`)}と{String.raw(`a{b}`)}です．\n\n",
            "<A b={[`}、`]} c={dedent(`\n  function f() {\n    return 1\n  }\n`)} />本文，\n",
        );
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn mdx_invalid_expressions_are_reported() {
        assert!(format("mdx", "本文{1 2}、\n", &[]).is_err());
        assert!(format("mdx", "本文{'、\n", &[]).is_err());
    }

    #[test]
    fn expression_signals() {
        use super::expression_signal;
        use markdown::{MdxExpressionKind, MdxSignal};

        let kind = |source: &str, kind: MdxExpressionKind| match expression_signal(source, &kind) {
            MdxSignal::Ok => "ok",
            MdxSignal::Eof(..) => "eof",
            MdxSignal::Error(..) => "error",
        };
        let expression = MdxExpressionKind::Expression;
        let value = MdxExpressionKind::AttributeValueExpression;
        let spread = MdxExpressionKind::AttributeExpression;

        for (source, k) in [
            ("a", &expression),
            ("", &expression),
            ("  ", &expression),
            ("/* c */", &expression),
            ("// c\n", &expression),
            ("'}'", &expression),
            ("a, b", &expression),
            ("<b>{x}</b>", &expression),
            ("1 + 2", &value),
            ("...props", &spread),
            (" ...props ", &spread),
        ] {
            assert_eq!(kind(source, k.clone()), "ok", "{source}");
        }
        for (source, k) in [
            ("'", &expression),
            ("/* }", &expression),
            ("`${a", &expression),
            ("{a: 1", &expression),
            ("<b>{x", &expression),
            ("a +", &expression),
            ("\"", &value),
            ("...{a: '", &spread),
            // The added `}` closes the object, and `)` is unexpected.
            ("...{a: 1", &spread),
            ("...[{", &spread),
            ("`", &expression),
            ("/[", &expression),
            ("<b c=\"", &expression),
            ("f(`a", &expression),
            ("[`", &expression),
            ("f(`${a}", &value),
            // Complete code with an error that reaches the end.
            ("x as any", &expression),
            ("1 2", &expression),
        ] {
            assert_eq!(kind(source, k.clone()), "eof", "{source}");
        }
        // Invalid code with an error that does not reach the end.
        for (source, offset) in [("1 2 3", 2), ("1 2 3 4", 2)] {
            match expression_signal(source, &expression) {
                MdxSignal::Error(_, at, ..) => assert_eq!(at, offset, "{source}"),
                _ => panic!("expected an error: {source}"),
            }
        }
        assert_eq!(kind("a b c", spread.clone()), "error");
        assert_eq!(kind("a b", spread.clone()), "eof");
        // An error at the added `}` is at the `}` of the document.
        for (source, offset) in [("...", 3), ("... ", 4), ("...a +", 6)] {
            match expression_signal(source, &spread) {
                MdxSignal::Error(_, at, ..) => assert_eq!(at, offset, "{source}"),
                _ => panic!("expected an error: {source}"),
            }
        }
    }

    #[test]
    fn mdx_expression_errors_point_at_the_expression() {
        let error = format("mdx", "a\n\nb {1 2 3}、\n\nc\n", &[]).unwrap_err();
        assert!(error.contains(" 3:6: "), "{error}");
        let error = format("mdx", "<A {...} />本文、\n\n次。\n", &[]).unwrap_err();
        assert!(error.contains(" 1:8: "), "{error}");
        // An error that reaches the end of the code asks markdown-rs to read
        // on to the next `}`. With none, it is reported where markdown-rs
        // stops looking: at the end of the document after a flow expression,
        // and at the end of the paragraph after a text expression. Columns
        // count bytes.
        for (input, place) in [
            ("{x as any}\n\n本文、\n\n段落。\n", " 6:1: "),
            ("{1 2}\n\n本文、\n\n段落。\n", " 6:1: "),
            ("本文{a 'b'}です、\n\n段落、\n", " 1:23: "),
            ("本文{a \"b\"}です、\n\n段落、\n", " 1:23: "),
            ("本文{a 'b\\'c'}です、\n\n段落、\n", " 1:26: "),
        ] {
            let error = format("mdx", input, &[]).unwrap_err();
            assert!(error.contains(place), "{error}");
        }
    }

    #[test]
    fn mdx_spread_attributes_hold_a_single_spread() {
        use super::expression_signal;
        use markdown::{MdxExpressionKind, MdxSignal};
        let spread = MdxExpressionKind::AttributeExpression;
        for source in ["...c,", "/* x */ ...c /* y */", "...a // c\n", "...{a: 1}"] {
            assert!(
                matches!(expression_signal(source, &spread), MdxSignal::Ok),
                "{source}"
            );
        }
        for (source, offset) in [
            // At the second property.
            ("...c, d", 6),
            ("...c, ...d", 6),
            // At the property that is not a spread.
            ("a", 0),
            (" a, ...c", 1),
            // Empty.
            ("", 0),
            ("/* x */", 0),
        ] {
            match expression_signal(source, &spread) {
                MdxSignal::Error(_, at, ..) => assert_eq!(at, offset, "{source}"),
                _ => panic!("expected an error: {source}"),
            }
        }
        // The `}` may be in a line comment, as in `{...a // c}\n}`, or close
        // the inner object, as in `{...{a: 1 // c}\n}}`.
        for source in ["...a // c", "...a // ", "...{a: 1 // c"] {
            assert!(
                matches!(expression_signal(source, &spread), MdxSignal::Eof(..)),
                "{source}"
            );
        }
        // A spread is only allowed as an attribute.
        for kind in [
            MdxExpressionKind::Expression,
            MdxExpressionKind::AttributeValueExpression,
        ] {
            assert!(
                matches!(expression_signal("...c", &kind), MdxSignal::Error(..)),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn mdx_rejects_what_mdx_js_rejects_in_spreads() {
        // The positions are those of mdx-js 3.1.1.
        for (input, at) in [
            ("本文<A\n  {...a // c} />です、\n", " 2:4: "),
            ("<A {...c, d} />本文、\n", " 1:11: "),
            ("<A {a} />本文、\n", " 1:5: "),
            ("<A {} />本文、\n", " 1:5: "),
            ("<A b={...c} />本文、\n", " 1:7: "),
            ("{...a}\n\n本文、\n", " 1:2: "),
            // markdown-rs and mdx-js check whether the later line starts a
            // flow expression, and pass the spread as a plain expression.
            ("本文、<A\n  {...c}\n/>です。\n", " 2:4: "),
            ("本文、<A b={x}\n  {...c} />です。\n", " 2:4: "),
            ("- 本文、<A\n  {...c} />です。\n", " 2:4: "),
            ("<B>\n  本文、<A\n    {...c} />です。\n</B>\n", " 3:6: "),
        ] {
            let error = format("mdx", input, &[]).unwrap_err();
            assert!(error.contains(at), "{input}: {error}");
        }
        // markdown-rs counts columns in bytes, and mdx-js in characters (1:4).
        let error = format("mdx", "本文{...a}です、\n", &[]).unwrap_err();
        assert!(error.contains(" 1:8: "), "{error}");
    }

    #[test]
    fn mdx_accepts_what_mdx_js_accepts_in_spreads() {
        for input in [
            "<A {...c,} />本文、\n",
            "<A {/* x */ ...c /* y */} />本文、\n",
            "<A {...a // c\n} />本文、\n",
            "<A {...{a: 1 // c}\n}} />本文、\n",
            // The first `}` is in the line comment.
            "<A {...a // c}\n} />本文、\n",
            "<A {...a // }\n} />本文、\n",
            "本文、<A {...c}\n/>です。\n",
            // A tag in flow reads its later lines itself.
            "<A\n  b={1}\n  {...c}\n/>\n\n本文、\n",
        ] {
            let expected = input.replace('、', "，").replace('。', "．");
            assert_eq!(mdx(input), expected, "{input}");
        }
    }

    #[test]
    fn mdx_line_comments_hiding_the_closing_brace() {
        use super::expression_signal;
        use markdown::{MdxExpressionKind, MdxSignal};
        let expression = MdxExpressionKind::Expression;
        let value = MdxExpressionKind::AttributeValueExpression;
        // The `}` is in the comment, so markdown-rs reads on to the next `}`.
        for (source, kind) in [
            ("a // c", &expression),
            ("a // ", &expression),
            ("// c", &expression),
            ("a // c", &value),
            ("// c", &value),
        ] {
            assert!(
                matches!(expression_signal(source, kind), MdxSignal::Eof(..)),
                "{source}"
            );
        }
        for source in [
            "a // c\n",
            "// c\n",
            "'//'",
            "`//`",
            "a /* // */",
            "/\\/\\//.test(x)",
            "<a href=\"http://a.example\">t</a>",
            "1 / 2 / 3",
        ] {
            assert!(
                matches!(expression_signal(source, &expression), MdxSignal::Ok),
                "{source}"
            );
        }

        // Accepted by mdx-js 3.1.1: the expression ends at the next `}`.
        for input in [
            "{a // }\n}\n\n本文、\n",
            "本文、{a // c}\n}です。\n",
            "<A b={a // c}\n} />本文、\n",
            "本文、{// c\n}です。\n",
        ] {
            let expected = input.replace('、', "，").replace('。', "．");
            assert_eq!(mdx(input), expected, "{input}");
        }
        // Rejected by mdx-js 3.1.1. The string `'、'` is code, not prose.
        for input in [
            "{a // }\n'、'}\n\n本文、\n",
            "本文{a // }\n'、'}です、\n",
            "{a // c}\n\n本文、\n",
            "<A b={a // c} />本文、\n",
            "{// c}\n\n本文、\n",
            "<A {...a // c} />本文、\n",
        ] {
            assert!(format("mdx", input, &[]).is_err(), "{input}");
        }
        // Without a later `}`, at the end of the document.
        let error = format("mdx", "<A {...a // c} />本文、\n\n次。\n", &[]).unwrap_err();
        assert!(error.contains(" 4:1: "), "{error}");
        assert!(error.contains("hides the closing brace"), "{error}");
    }

    #[test]
    fn mdx_empty_attribute_values_are_errors() {
        // At the start of the code, as in mdx-js 3.1.1.
        for input in [
            "<A b={} />本文、\n",
            "<A b={ } />本文、\n",
            "<A b={/* c */} />本文、\n",
            "<A b={// c\n} />本文、\n",
        ] {
            let error = format("mdx", input, &[]).unwrap_err();
            assert!(error.contains(" 1:7: "), "{input}: {error}");
            assert!(error.contains("Unexpected empty expression"), "{error}");
        }
        // Empty expressions outside tags are allowed.
        assert_eq!(mdx("{}\n\n本文、\n"), "{}\n\n本文，\n");
        assert_eq!(mdx("本文{ }です、\n"), "本文{ }です，\n");
    }

    #[test]
    fn mdx_esm_with_regex_and_jsx_text() {
        let input = "export const re = /'/\n\nexport const a = <div>it's</div>\n\n本文、です。\n";
        let expected =
            "export const re = /'/\n\nexport const a = <div>it's</div>\n\n本文，です．\n";
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn mdx_esm_with_jsx_closing_tags() {
        let esm = concat!(
            "export const List = ({items}) => (\n",
            "  <ul>{items.map((item) => <li key={item}>{item}</li>)}</ul>\n",
            ")\n",
            "\n",
            "export const Nums = () => <div>{[1, 2].map(n => <span>{n}</span>)}</div>\n",
            "\n",
        );
        let input = format!("{esm}本文、です。\n");
        let expected = format!("{esm}本文，です．\n");
        assert_eq!(mdx(&input), expected);
    }

    #[test]
    fn mdx_esm_with_blank_lines_in_jsx_text() {
        let esm = concat!(
            "export const Notice = () => (\n",
            "  <aside>\n",
            "    この記事は古い情報を含みます。\n",
            "\n",
            "    最新版を参照してください。\n",
            "  </aside>\n",
            ")\n",
            "\n",
            "export const A = <div>text\n\n</div>\n",
            "\n",
        );
        let input = format!("{esm}本文、\n");
        let expected = format!("{esm}本文，\n");
        assert_eq!(mdx(&input), expected);
    }

    #[test]
    fn mdx_esm_errors_point_at_the_statement() {
        // The error reaches the end of the block, so the following lines are
        // added to the code, and then the error is reported where it is.
        let error = format("mdx", "a\n\nexport const a = x as any\n\nb\n\nc\n", &[]).unwrap_err();
        assert!(error.contains(" 3:18: Type assertion"), "{error}");
    }

    #[test]
    fn mdx_esm_errors_at_the_end_of_the_document_point_at_the_error() {
        // No lines are left to add, so the error is reported where it is,
        // not at the end of the document (3:1). Columns count bytes.
        for input in [
            "export const a = 1\n本文、\n",
            "export const a = 1\r\n本文、\r\n\r\n",
            "a\n\nexport const a = 1\n本文、",
        ] {
            let error = format("mdx", input, &[]).unwrap_err();
            assert!(error.contains(":7: Invalid Character `、`"), "{error}");
        }
        // An unfinished statement is reported at the brace left open.
        let error = format("mdx", "a\n\nexport function f() {\n\n  1\n", &[]).unwrap_err();
        assert!(error.contains(" 3:21: Expected `}`"), "{error}");
        // A block that only looks like the end of the document goes on.
        let input = "export const a = [\n\n  '、',\n]\n\n> export const a = [\n";
        assert!(format("mdx", input, &[]).is_ok());
        // So does a block with the same text as the end of the document.
        for input in [
            "export const a = `\n\nexport const a = `\n",
            "export const a = `\r\n\r\nexport const a = `\r\n",
        ] {
            assert!(format("mdx", input, &[]).is_ok(), "{input:?}");
        }
        // Code still unfinished at the end of the document is an error.
        assert!(format("mdx", "export const a = (\n\nexport const a = (\n", &[]).is_err());
    }

    #[test]
    fn mdx_esm_with_jsx_text_and_self_closing_tags() {
        // Cases reported in review: `/>`, a URL and an unmatched `(` in JSX
        // text, and a regular expression right after `return`.
        let esm = concat!(
            "export const G = ({s}) => (\n",
            "  <div>{s.map((x) => <img src={x} />)}</div>\n",
            ")\n",
            "\n",
            "export const L = ({ls}) => <ul>{ls.map((l) => <li key={l}>https://a.example</li>)}</ul>\n",
            "\n",
            "export const A = () => <p>(注、</p>\n",
            "\n",
            "export function f(x) {\n  return /{/.test(x)\n}\n",
            "\n",
        );
        let input = format!("{esm}本文、です。\n");
        let expected = format!("{esm}本文，です．\n");
        assert_eq!(mdx(&input), expected);
    }

    #[test]
    fn link_text_equal_to_url_is_converted() {
        assert_eq!(md("[a、b](a、b)\n"), "[a，b](a、b)\n");
    }

    #[test]
    fn mdx_does_not_treat_indentation_as_code() {
        assert_eq!(
            mdx("本文、\n\n    字下げ、です。\n"),
            "本文，\n\n    字下げ，です．\n"
        );
    }

    #[test]
    fn parser_panics_are_reported() {
        // Unfinished documents on which markdown-rs 1.0.0 panics.
        for text in [
            "- 項目\n  ```\n  x\n1. 番号、\n",
            "- ```\n1. 番号\n",
            "- $$\n1. 番号\n",
        ] {
            for language in ["markdown", "mdx"] {
                let error = format(language, text, &[]).unwrap_err();
                assert!(error.contains("the parser panicked"), "{error}");
            }
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        // A small stack like that of the thread that handles requests (1 MiB
        // for the main thread on Windows). A stack overflow would abort the
        // whole test process instead of failing this test.
        let small_stack = std::thread::Builder::new().stack_size(1 << 20);
        small_stack
            .spawn(|| {
                let depth = 10_000;
                let quote = ">".repeat(depth);
                assert_eq!(
                    md(&format!("{quote} 引用、\n")),
                    format!("{quote} 引用，\n")
                );
                let open = "<A>".repeat(depth);
                let close = "</A>".repeat(depth);
                assert_eq!(
                    mdx(&format!("{open}本文、{close}\n")),
                    format!("{open}本文，{close}\n")
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn parser_thread_falls_back_to_a_smaller_stack() {
        // No system can start a thread with a 1 PiB stack, larger than the
        // address space.
        let too_large = 1 << 50;
        assert_eq!(run_on_parser_thread(&[too_large, 1 << 20], || Ok(1)), Ok(1));
        let error = run_on_parser_thread(&[too_large], || Ok(1)).unwrap_err();
        assert!(
            error.contains("could not start the parser thread"),
            "{error}"
        );
    }

    #[test]
    fn mdx_parse_error_is_reported() {
        assert!(format("mdx", "<Callout>\n本文、\n", &[]).is_err());
    }

    #[test]
    fn frontmatter_values_are_converted() {
        let input = "---\ntitle: 研究、概要。\ntags: [機械学習、統計]\n---\n\n本文、です。\n";
        let expected = "---\ntitle: 研究，概要．\ntags: [機械学習，統計]\n---\n\n本文，です．\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn frontmatter_comments_after_anchors_are_untouched() {
        let input = "---\na: &x # 注、\n  値、\nb: !!str # 注、\n  値、\n---\n\n本文、\n";
        let expected = "---\na: &x # 注、\n  値，\nb: !!str # 注、\n  値，\n---\n\n本文，\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn invalid_frontmatter_is_reported() {
        use super::{Flavor, convertible_ranges};
        use crate::format::{FormatOptions, apply};

        let options = FormatOptions {
            frontmatter_exclude_keys: &[],
        };
        for (input, expected, line) in [
            // Indented with a tab.
            (
                "---\na:\n\t- x、\n---\n本文、\n",
                "---\na:\n\t- x、\n---\n本文，\n",
                3,
            ),
            (
                "---\ntitle: 題、\ndesc: a: b、\n---\n本文、\n",
                "---\ntitle: 題、\ndesc: a: b、\n---\n本文，\n",
                3,
            ),
            (
                "---\r\ntitle: 題、\r\ndesc: a: b、\r\n---\r\n本文、\r\n",
                "---\r\ntitle: 題、\r\ndesc: a: b、\r\n---\r\n本文，\r\n",
                3,
            ),
            (
                "---\rtitle: 題、\rdesc: a: b、\r---\r本文、\r",
                "---\rtitle: 題、\rdesc: a: b、\r---\r本文，\r",
                3,
            ),
        ] {
            for flavor in [Flavor::Markdown, Flavor::Mdx] {
                let conversion = convertible_ranges(input, flavor, &options).unwrap();
                assert_eq!(apply(input, &conversion.ranges), expected);
                assert_eq!(conversion.warnings.len(), 1, "{input}");
                let warning = &conversion.warnings[0];
                assert!(
                    warning.contains(&format!("invalid YAML at line {line}:")),
                    "{warning}"
                );
            }
        }

        let input = "---\ntitle: 題、\n---\n本文、\n";
        let conversion = convertible_ranges(input, Flavor::Markdown, &options).unwrap();
        assert!(conversion.warnings.is_empty());
    }

    #[test]
    fn failed_parse_without_literal_autolinks_is_reported() {
        use super::{Flavor, convertible_ranges};
        use crate::format::{FormatOptions, apply};

        let options = FormatOptions {
            frontmatter_exclude_keys: &[],
        };
        // Without literal autolinks, `{a b}` is an invalid expression, so the
        // second parse fails. The paragraphs with links that may take in other
        // constructs are left as they are.
        for (input, expected, lines) in [
            (
                "API（https://a.example/q={a b}）を参照、です。\n\n別の段落、です。https://a.example/`a`）後、\n",
                "API（https://a.example/q={a b}）を参照、です。\n\n別の段落、です。https://a.example/`a`）後、\n",
                "at lines 1, 3,",
            ),
            // Code and math that run on past the link (reported in review).
            (
                "https://a.example/`a 、`です。 https://a.example/{a b}\n",
                "https://a.example/`a 、`です。 https://a.example/{a b}\n",
                "at line 1,",
            ),
            (
                "https://a.example/$a 、$です。 https://a.example/{a b}\n",
                "https://a.example/$a 、$です。 https://a.example/{a b}\n",
                "at line 1,",
            ),
            (
                "https://a.example/`a）後 、`です。 https://a.example/{a b}\n",
                "https://a.example/`a）後 、`です。 https://a.example/{a b}\n",
                "at line 1,",
            ),
            // The whole paragraph, not the emphasis or line.
            (
                "前、**https://a.example/`a** 、`です。\n\n次、https://a.example/{a b}\n",
                "前、**https://a.example/`a** 、`です。\n\n次、https://a.example/{a b}\n",
                "at lines 1, 3,",
            ),
            (
                "前、https://a.example/`a\n、`です。\n\n次、https://a.example/{a b}\n",
                "前、https://a.example/`a\n、`です。\n\n次、https://a.example/{a b}\n",
                "at lines 1, 4,",
            ),
            (
                "# 題、https://a.example/`a 、`です。\n\n本文、\n\n次、https://a.example/{a b}\n",
                "# 題、https://a.example/`a 、`です。\n\n本文，\n\n次、https://a.example/{a b}\n",
                "at lines 1, 5,",
            ),
            (
                "| 表、https://a.example/`a 、` | 隣、 |\n| - | - |\n\n次、https://a.example/{a b}\n",
                "| 表、https://a.example/`a 、` | 隣， |\n| - | - |\n\n次、https://a.example/{a b}\n",
                "at lines 1, 4,",
            ),
            (
                "公式（https://a.example/{a、）です。\n",
                "公式（https://a.example/{a、）です。\n",
                "at line 1,",
            ),
            (
                "\u{feff}a（https://a.example/[a]）、\nb（https://a.example/`c`）、\nc https://a.example/{a b}\n",
                "\u{feff}a（https://a.example/[a]）、\nb（https://a.example/`c`）、\nc https://a.example/{a b}\n",
                "at line 1,",
            ),
            // Without literal autolinks, `{a` is an unclosed expression.
            (
                "本文、https://a.example/q={a\n\n次、です。\n",
                "本文、https://a.example/q={a\n\n次，です．\n",
                "at line 1,",
            ),
            // A `]` in the link closes a `[` before it (reported in review).
            (
                "前、[公式、https://a.example/]です。\n\n次、https://b.example/{a\n\n[公式、https://a.example/]: https://c.example\n",
                "前、[公式、https://a.example/]です。\n\n次、https://b.example/{a\n\n[公式、https://a.example/]: https://c.example\n",
                "at lines 1, 3,",
            ),
            (
                "注[^注、https://a.example/]です。\n\n次、https://b.example/{a\n\n[^注、https://a.example/]: 脚注、\n",
                "注[^注、https://a.example/]です。\n\n次、https://b.example/{a\n\n[^注、https://a.example/]: 脚注，\n",
                "at lines 1, 3,",
            ),
            // Links in alt text and labels, which are not converted, take in
            // what makes the second parse fail (reported in review).
            (
                "![図 https://a.example/{a](a.png)、です。b}\n\n次、https://d.example/`x`、\n",
                "![図 https://a.example/{a](a.png)、です。b}\n\n次、https://d.example/`x`、\n",
                "at lines 1, 3,",
            ),
            (
                "前、![図 https://a.example/{a][r]、です。b}\n\n本文、\n\n[r]: a.png\n",
                "前、![図 https://a.example/{a][r]、です。b}\n\n本文，\n\n[r]: a.png\n",
                "at line 1,",
            ),
            (
                "[公式 https://a.example/{a b}]、です。\n\n本文、\n\n[公式 https://a.example/{a b}]: https://c.example\n",
                "[公式 https://a.example/{a b}]、です。\n\n本文，\n\n[公式 https://a.example/{a b}]: https://c.example\n",
                "at line 1,",
            ),
        ] {
            let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
            assert_eq!(apply(input, &conversion.ranges), expected);
            assert_eq!(conversion.warnings.len(), 1, "{input}");
            let warning = &conversion.warnings[0];
            assert!(warning.contains(lines), "{warning}");
            assert!(warning.contains("without literal autolinks: "), "{warning}");
        }

        // Nothing to convert is left unconverted (reported in review).
        for input in [
            "See https://a.example/{a b} for details.\n",
            "本文 https://a.example/{a b} です\n",
            "本文，https://a.example/{a b}です．\n",
        ] {
            let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
            assert_eq!(apply(input, &conversion.ranges), input);
            assert!(conversion.warnings.is_empty(), "{input}");
        }

        // The second parse succeeds.
        let input = "公式（https://a.example）は{'、'}です。\n";
        let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
        assert_eq!(
            apply(input, &conversion.ranges),
            "公式（https://a.example）は{'、'}です．\n"
        );
        assert!(conversion.warnings.is_empty());

        let input = "前、[公式、https://a.example/]です。\n\n[公式、https://a.example/]: https://c.example\n";
        let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
        assert_eq!(
            apply(input, &conversion.ranges),
            "前，[公式、https://a.example/]です．\n\n[公式、https://a.example/]: https://c.example\n"
        );
        assert!(conversion.warnings.is_empty());

        // Alt text is left as it is, with or without links in it.
        for (input, expected) in [
            (
                "![図 https://a.example/`、`](a.png)、です。\n",
                "![図 https://a.example/`、`](a.png)，です．\n",
            ),
            (
                "![図、https://a.example/](https://b.example/{a})、です。\n",
                "![図、https://a.example/](https://b.example/{a})，です．\n",
            ),
            (
                "[公式、https://a.example/`、`]です。\n\n[公式、https://a.example/`、`]: https://c.example\n",
                "[公式、https://a.example/`、`]です．\n\n[公式、https://a.example/`、`]: https://c.example\n",
            ),
            // Without literal autolinks, `` `x](a.png)、` `` is code. With
            // only the link in the alt text, the document is still parsed
            // again (reported in review).
            (
                "![図 https://a.example/`x](a.png)、`です。\n",
                "![図 https://a.example/`x](a.png)、`です．\n",
            ),
            (
                "![図 https://a.example/`x][r]、`です。\n\n[r]: a.png\n",
                "![図 https://a.example/`x][r]、`です．\n\n[r]: a.png\n",
            ),
            (
                "[公式 https://a.example/`x]、`です。\n\n[公式 https://a.example/`x]: https://c.example\n",
                "[公式 https://a.example/`x]、`です．\n\n[公式 https://a.example/`x]: https://c.example\n",
            ),
            // Alt text with `[` but no link.
            (
                "![配列 \\[1、2\\]](a.png)、です。\n",
                "![配列 \\[1、2\\]](a.png)，です．\n",
            ),
        ] {
            let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
            assert_eq!(apply(input, &conversion.ranges), expected);
            assert!(conversion.warnings.is_empty(), "{input}");
        }

        // When the second parse fails, the blocks with images whose alt text
        // holds no link are converted.
        for (input, expected, lines) in [
            (
                "![配列 \\[1、2\\]](a.png)、です。\n\n次、https://b.example/{a b}\n",
                "![配列 \\[1、2\\]](a.png)，です．\n\n次、https://b.example/{a b}\n",
                "at line 3,",
            ),
            (
                "![配列 \\[1、2\\]](a.png)、です。![図 https://a.example/{a](a.png)\n\n次、https://b.example/`x`、\n",
                "![配列 \\[1、2\\]](a.png)、です。![図 https://a.example/{a](a.png)\n\n次、https://b.example/`x`、\n",
                "at lines 1, 3,",
            ),
        ] {
            let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
            assert_eq!(apply(input, &conversion.ranges), expected);
            assert_eq!(conversion.warnings.len(), 1, "{input}");
            assert!(
                conversion.warnings[0].contains(lines),
                "{:?}",
                conversion.warnings
            );
        }
    }

    #[test]
    fn literal_autolinks_in_code_elements_are_checked() {
        // Without literal autolinks, `` `a</code>、です` `` is code. The text
        // in code elements is not converted, but links there are checked as
        // elsewhere (reported in review).
        for (input, expected) in [
            (
                "本文<code>https://x.example/`a</code>、です`。\n",
                "本文<code>https://x.example/`a</code>、です`．\n",
            ),
            (
                "本文<kbd>https://x.example/`a</kbd>、です`。\n",
                "本文<kbd>https://x.example/`a</kbd>、です`．\n",
            ),
            (
                "本文、<code>https://x.example/a、</code>、です。\n",
                "本文，<code>https://x.example/a、</code>，です．\n",
            ),
        ] {
            assert_eq!(md(input), expected);
        }
        // Found by random testing in review. Without literal autolinks,
        // `{/* 、 */}` is in the alt text of the image.
        let input = "![> $、${/* 、 */}<pre>http://b.example[r][]](u)1. [^1]</pre>。\n\n[r]: x\n";
        assert!(md(input).contains("{/* 、 */}"), "{}", md(input));

        let options = super::FormatOptions {
            frontmatter_exclude_keys: &[],
        };
        // Without literal autolinks, `{a</code>、です}` is an expression that
        // cannot be parsed.
        let input = "本文<code>https://x.example/{a</code>、です}。\n\n次、です。\n";
        let conversion = super::convertible_ranges(input, super::Flavor::Mdx, &options).unwrap();
        assert_eq!(
            crate::format::apply(input, &conversion.ranges),
            "本文<code>https://x.example/{a</code>、です}。\n\n次，です．\n"
        );
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        assert!(conversion.warnings[0].contains("at line 1,"));

        // Both parses take the text after the elements as prose.
        let input = "<code>https://x.example/`a、`</code>、です。\n\n<pre>\nhttps://x.example/`a、\n</pre>\n\n次、です。\n";
        let conversion = super::convertible_ranges(input, super::Flavor::Mdx, &options).unwrap();
        assert_eq!(
            crate::format::apply(input, &conversion.ranges),
            "<code>https://x.example/`a、`</code>，です．\n\n<pre>\nhttps://x.example/`a、\n</pre>\n\n次，です．\n"
        );
        assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    }

    #[test]
    fn panics_in_the_parse_without_literal_autolinks_are_parse_failures() {
        use super::{Flavor, FormatOptions, convertible_ranges};
        use crate::format::apply;

        let options = FormatOptions {
            frontmatter_exclude_keys: &[],
        };
        // markdown-rs 1.0.0 panics when parsing these without literal
        // autolinks. Only the heading is left unconverted, as when the parse
        // returns an error (reported in review).
        for input in [
            "見出し、<A>https://x.example/`</A>`\n===\n\n本文、です。\n",
            "見出し、<A>https://x.example/[</A>](u)\n===\n\n本文、です。\n",
        ] {
            let conversion = convertible_ranges(input, Flavor::Mdx, &options).unwrap();
            let expected = input.replace("本文、です。", "本文，です．");
            assert_eq!(apply(input, &conversion.ranges), expected);
            assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
            let warning = &conversion.warnings[0];
            assert!(warning.contains("at line 1,"), "{warning}");
            assert!(warning.contains("the parser panicked"), "{warning}");
        }
    }

    #[test]
    fn images_are_taken_to_hold_links_if_their_alt_text_cannot_be_checked() {
        use super::{Flavor, Message, collect, parse, prose_outside_links};
        use crate::format::apply;

        let input = "![配列 \\[1、2\\]](a.png)、です。\n\n![図](a.png)、です。\n\n次、https://b.example/{a b}\n";
        let tree = parse(input, Flavor::Mdx, false, true, true).unwrap();
        let (mut prose, mut links) = (Vec::new(), Vec::new());
        collect(&tree, input, &mut prose, &mut links);
        let message = parse(input, Flavor::Mdx, false, false, true).unwrap_err();
        let failure = || {
            Err(Message {
                place: None,
                reason: "failure".to_string(),
                rule_id: Box::new("test".to_string()),
                source: Box::new("test".to_string()),
            })
        };
        let mut warnings = Vec::new();
        let ranges = prose_outside_links(input, prose, links, &message, failure, &mut warnings);
        assert_eq!(
            apply(input, &ranges),
            "![配列 \\[1、2\\]](a.png)、です。\n\n![図](a.png)，です．\n\n次、https://b.example/{a b}\n"
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("at lines 1, 5,"), "{warnings:?}");
        assert!(
            warnings[1].contains("alt text to have URLs without `<>` at line 1,"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].ends_with("without images: failure (test:test)"),
            "{warnings:?}"
        );
    }

    #[test]
    fn failed_parse_with_many_literal_autolinks_takes_linear_time() {
        use super::{Flavor, convertible_ranges};
        use crate::format::{FormatOptions, apply};

        // Counting the line breaks from the start of the document for each
        // link took seconds here (reported in review).
        let mut input = "https://a.example/`x` 、\n\n".repeat(10_000);
        input.push_str("https://b.example/{a b}\n");
        let options = FormatOptions {
            frontmatter_exclude_keys: &[],
        };
        let conversion = convertible_ranges(&input, Flavor::Mdx, &options).unwrap();
        assert_eq!(apply(&input, &conversion.ranges), input);
        let warning = &conversion.warnings[0];
        assert!(warning.contains("at lines 1, 3, 5, "), "{warning}");
        assert!(warning.contains(", 19999, could not"), "{warning}");
    }

    #[test]
    fn frontmatter_excluded_keys() {
        let input = "---\ntitle: 題、\nslug: 題、\n---\n本文、\n";
        let output = format("mdx", input, &["slug"]).unwrap();
        assert_eq!(output, "---\ntitle: 題，\nslug: 題、\n---\n本文，\n");
    }

    #[test]
    fn byte_order_marks_are_skipped() {
        // ESM on the first line is still ESM, as in mdx-js.
        for input in [
            "\u{feff}export const t = '題、'\n\n<A>本文、</A>\n",
            "\u{feff}import a from 'b、'\n\n本文、\n",
        ] {
            assert_eq!(mdx(input), input.replace("本文、", "本文，"), "{input:?}");
        }
        // The ranges are shifted back past the mark.
        let input = "\u{feff}---\ntitle: 題、\nslug: 題、\n---\n本文、`、`\n";
        let expected = "\u{feff}---\ntitle: 題，\nslug: 題、\n---\n本文，`、`\n";
        assert_eq!(format("markdown", input, &["slug"]).unwrap(), expected);
        assert_eq!(format("mdx", input, &["slug"]).unwrap(), expected);
    }

    #[test]
    fn crlf_line_endings() {
        let input = "---\r\ntitle: 題、\r\n---\r\n\r\n本文、`、`です。\r\n";
        let expected = "---\r\ntitle: 題，\r\n---\r\n\r\n本文，`、`です．\r\n";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn cr_line_endings() {
        let input = "---\rtitle: 題、\rtags:\r  - 一、\r---\r\r本文、`、`です。\r";
        let expected = "---\rtitle: 題，\rtags:\r  - 一，\r---\r\r本文，`、`です．\r";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
        // Mixed line endings.
        let input = "---\r\na: x、\rb: y、\n---\n本文、\n";
        let expected = "---\r\na: x，\rb: y，\n---\n本文，\n";
        assert_eq!(md(input), expected);
        // Block scalars and comments after anchors (reported in review).
        let input = "---\rc: |\r  本、\rd: >-\r  本、\r  二。\ra: &x # 注、\r  値、\r---\r本文、\r";
        let expected =
            "---\rc: |\r  本，\rd: >-\r  本，\r  二．\ra: &x # 注、\r  値，\r---\r本文，\r";
        assert_eq!(md(input), expected);
        assert_eq!(mdx(input), expected);
    }

    #[test]
    fn line_breaks() {
        assert_eq!(super::line_breaks("a\r\nb\rc\nd"), 3);
        assert_eq!(super::line_breaks(""), 0);
    }

    #[test]
    fn opening_fences_without_a_closing_one_do_not_hide_containers() {
        for (input, expected) in [
            (
                "---\n\n本文、\n\n- ```js\n  const a = \"、\";\n  ```\n",
                "---\n\n本文，\n\n- ```js\n  const a = \"、\";\n  ```\n",
            ),
            (
                "+++\n\n> ~~~\n> a、\n> ~~~\n\n本文、\n",
                "+++\n\n> ~~~\n> a、\n> ~~~\n\n本文，\n",
            ),
            (
                "---\n\n> [図、]: ./図、.png\n\n本文、\n",
                "---\n\n> [図、]: ./図、.png\n\n本文，\n",
            ),
            (
                "---\ntitle: 題、\n\n- ```\n  a、\n  ```\n",
                "---\ntitle: 題，\n\n- ```\n  a、\n  ```\n",
            ),
            // Parsed again without literal autolinks.
            (
                "---\n\n（https://a.example）は`、`、\n\n- ```\n  a、\n  ```\n",
                "---\n\n（https://a.example）は`、`，\n\n- ```\n  a、\n  ```\n",
            ),
        ] {
            assert_eq!(md(input), expected);
            assert_eq!(mdx(input), expected);
        }
    }

    #[test]
    fn opening_fences_without_a_closing_one_do_not_break_jsx_and_expressions() {
        // In MDX, the lines of the block quotes and lists taken as
        // paragraphs end up in JSX and expressions that fail to parse.
        for (input, expected) in [
            (
                "---\n\n本文、です。\n\n> <Chart\n>   data={[1, 2]}\n> />\n",
                "---\n\n本文，です．\n\n> <Chart\n>   data={[1, 2]}\n> />\n",
            ),
            (
                "---\n\n本文、です。\n\n> {items.map((item) => (\n>   <li key={item}>{item}</li>\n> ))}\n",
                "---\n\n本文，です．\n\n> {items.map((item) => (\n>   <li key={item}>{item}</li>\n> ))}\n",
            ),
            (
                "---\n\n本文、です。\n\n- {items.map((item) => (\n    <li key={item}>{item}</li>\n  ))}\n",
                "---\n\n本文，です．\n\n- {items.map((item) => (\n    <li key={item}>{item}</li>\n  ))}\n",
            ),
            (
                "+++\n\n本文、です。\n\n> ~~~js\n> const a = {\n> ~~~\n",
                "+++\n\n本文，です．\n\n> ~~~js\n> const a = {\n> ~~~\n",
            ),
        ] {
            assert_eq!(mdx(input), expected);
        }
        // With closed frontmatter, an error in the document is reported.
        for input in [
            "---\ntitle: 題、\n---\n\n本文{1 2 3}、\n",
            "+++\ntitle = \"題、\"\n+++\n\n<A>本文、\n",
        ] {
            assert!(format("mdx", input, &[]).is_err(), "{input}");
        }
    }

    #[test]
    fn opening_fences_without_a_closing_one_in_documents_without_a_final_line_ending() {
        // markdown-rs 1.0.0 panics on these when it looks for frontmatter.
        for (input, expected) in [
            (
                "---\n\n本文、です。\n\n- 項目、",
                "---\n\n本文，です．\n\n- 項目，",
            ),
            (
                "---\n\n本文、です。\n\n> 引用、",
                "---\n\n本文，です．\n\n> 引用，",
            ),
            (
                "---\n\n本文、です。\n\n[^1]: 注、",
                "---\n\n本文，です．\n\n[^1]: 注，",
            ),
            (
                "+++\n\n本文、です。\n\n1. 番号、",
                "+++\n\n本文，です．\n\n1. 番号，",
            ),
            ("---\n\n>", "---\n\n>"),
        ] {
            assert_eq!(md(input), expected, "{input:?}");
            assert_eq!(mdx(input), expected, "{input:?}");
        }
    }

    #[test]
    fn keeps_html_blocks_after_block_quotes_and_lists_that_end_with_a_pipe() {
        // markdown-rs 1.0.0 ends these HTML blocks early, or does not start
        // them, when the last line before them was tried as a table head row.
        for input in [
            "> 出力を絞るときは grep につなぐ：ls |\n\n<script type=\"module\">\nconst a = \"、\";\n\nconst b = \"。\";\n</script>\n",
            "> 出力を絞るときは grep につなぐ：ls |\n\n<pre>\n一行目、\n\n二行目、\n</pre>\n",
            "- 区切りは a | b |\n<pre>\n一行目、\n\n二行目、\n</pre>\n",
            "> 出力を絞るときは grep につなぐ：ls |\n\n## 例\n\n```sh\nls\n```\n\n<pre>\n一行目、\n\n二行目、\n</pre>\n",
        ] {
            assert_eq!(md(input), input, "{input:?}");
            assert_eq!(mdx(input), input, "{input:?}");
        }
    }

    #[test]
    fn converts_prose_around_html_blocks() {
        let input = "> 引用、 |\n\n段落、\n\n<pre>\n一行目、\n\n二行目、\n</pre>\n\n| 表、 |\n| - |\n| セル、 |\n\n<div>\n中身、\n</div>\n\n本文、\n";
        let expected = "> 引用， |\n\n段落，\n\n<pre>\n一行目、\n\n二行目、\n</pre>\n\n| 表， |\n| - |\n| セル， |\n\n<div>\n中身、\n</div>\n\n本文，\n";
        assert_eq!(md(input), expected);
    }

    #[test]
    fn toml_frontmatter_is_left_alone() {
        let input = "+++\ntitle = \"題、\"\n+++\n\n本文、\n";
        assert_eq!(md(input), "+++\ntitle = \"題、\"\n+++\n\n本文，\n");
    }
}
