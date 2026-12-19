//! YAML frontmatter: values are converted, keys are not. Values under
//! excluded top-level keys are left untouched.

use std::ops::Range;

use granit_parser::{Event, Parser};

use super::replacement;

struct Container {
    is_mapping: bool,
    /// For mappings: whether the next node is a key.
    expect_key: bool,
    /// Whether this container itself is used as a mapping key.
    is_key: bool,
    /// Whether values inside this container may be converted.
    convert: bool,
    /// For the top-level mapping: the key whose value is being read.
    current_key: Option<String>,
}

/// A syntax error in the YAML.
#[derive(Debug, PartialEq, Eq)]
pub struct YamlError {
    /// The line of the error in the YAML source (1-indexed).
    pub line: usize,
    pub message: String,
}

/// Returns the byte ranges of scalar values in `source`.
/// If the YAML cannot be parsed, returns the error and nothing is converted.
pub fn value_ranges(source: &str, exclude_keys: &[String]) -> Result<Vec<Range<usize>>, YamlError> {
    let mut ranges = Vec::new();
    let mut stack: Vec<Container> = Vec::new();

    // Comments are not used, and the number of them to look past is limited
    // if they are emitted.
    let options = granit_parser::options! { emit_comments: false };
    for result in Parser::new_from_str_with_options(source, options) {
        let (event, span) = result.map_err(|error| YamlError {
            line: error.marker().line(),
            message: error.info().to_string(),
        })?;

        match event {
            Event::Scalar { value, .. } => {
                let (is_key, convert) = node_role(&stack, exclude_keys);
                if is_key {
                    if stack.len() == 1 {
                        stack[0].current_key = Some(value.into_owned());
                    }
                } else if convert && value.chars().any(|c| replacement(c).is_some()) {
                    // The span of an empty block scalar at the end starts at
                    // its header, so values with nothing to convert are left
                    // out. Parsing a `&str` always gives byte ranges.
                    ranges.extend(span.byte_range());
                }
                finish_node(&mut stack, is_key);
            }
            Event::Alias { .. } => {
                let (is_key, _) = node_role(&stack, exclude_keys);
                if is_key {
                    forget_top_level_key(&mut stack);
                }
                finish_node(&mut stack, is_key);
            }
            Event::MappingStart { .. } | Event::SequenceStart { .. } => {
                let (is_key, convert) = node_role(&stack, exclude_keys);
                if is_key {
                    forget_top_level_key(&mut stack);
                }
                stack.push(Container {
                    is_mapping: matches!(event, Event::MappingStart { .. }),
                    expect_key: true,
                    is_key,
                    convert: convert && !is_key,
                    current_key: None,
                });
            }
            Event::MappingEnd { .. } | Event::SequenceEnd { .. } => {
                if let Some(container) = stack.pop() {
                    finish_node(&mut stack, container.is_key);
                }
            }
            _ => {}
        }
    }

    Ok(ranges)
}

/// The position and length of the first line break: `\r\n`, `\n` or `\r`.
pub(super) fn line_break(text: &str) -> Option<(usize, usize)> {
    let index = text.find(['\r', '\n'])?;
    let len = if text[index..].starts_with("\r\n") {
        2
    } else {
        1
    };
    Some((index, len))
}

/// Determines whether the next node is a mapping key and whether its
/// contents may be converted.
fn node_role(stack: &[Container], exclude_keys: &[String]) -> (bool, bool) {
    let Some(parent) = stack.last() else {
        return (false, true);
    };
    if parent.is_mapping && parent.expect_key {
        return (true, false);
    }
    if !parent.convert {
        return (false, false);
    }
    let excluded = stack.len() == 1
        && parent.is_mapping
        && parent
            .current_key
            .as_ref()
            .is_some_and(|key| exclude_keys.iter().any(|excluded| excluded == key));
    (false, !excluded)
}

/// A top-level key that is not a scalar (`? [k]`, `*alias`) has no name to
/// match against the excluded keys, so the previous key name is dropped.
fn forget_top_level_key(stack: &mut [Container]) {
    if let [top_level] = stack {
        top_level.current_key = None;
    }
}

fn finish_node(stack: &mut [Container], was_key: bool) {
    if let Some(parent) = stack.last_mut()
        && parent.is_mapping
    {
        parent.expect_key = !was_key;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(source: &str, exclude_keys: &[&str]) -> String {
        let keys: Vec<String> = exclude_keys.iter().map(|key| key.to_string()).collect();
        let ranges = value_ranges(source, &keys).unwrap_or_default();
        crate::format::apply(source, &ranges)
    }

    #[test]
    fn converts_values_not_keys() {
        assert_eq!(convert("題、: 値、\n", &[]), "題、: 値，\n");
    }

    #[test]
    fn quoted_and_multiline_values() {
        let source = "a: \"引用、\"\nb: '単一、'\nc: |\n  一行目、\n  二行目。\nd: >-\n  折り返し、\ne: 複数行の、\n  平文。\n";
        let expected = "a: \"引用，\"\nb: '単一，'\nc: |\n  一行目，\n  二行目．\nd: >-\n  折り返し，\ne: 複数行の，\n  平文．\n";
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn sequences_and_nested_mappings() {
        let source = "tags:\n  - 一、\n  - 二。\nflow: [三、, 四。]\nseo:\n  鍵、: 値、\n  list: [{内、: 外、}]\n";
        let expected = "tags:\n  - 一，\n  - 二．\nflow: [三，, 四．]\nseo:\n  鍵、: 値，\n  list: [{内、: 外，}]\n";
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn comments_are_untouched() {
        assert_eq!(
            convert("# 注、\na: 値、 # 注、\n", &[]),
            "# 注、\na: 値， # 注、\n"
        );
    }

    #[test]
    fn comments_after_quoted_values_are_untouched() {
        let source = concat!(
            "title: \"論文\" # 仮題、後で直す\n",
            "a: 'x、' # c、\n",
            "b: \"x、\\\"y、\\\"\" # \"c、\"\n",
            "c: 'it''s、' # d、\n",
            "list:\n  - \"x、\" # e、\n",
        );
        let expected = concat!(
            "title: \"論文\" # 仮題、後で直す\n",
            "a: 'x，' # c、\n",
            "b: \"x，\\\"y，\\\"\" # \"c、\"\n",
            "c: 'it''s，' # d、\n",
            "list:\n  - \"x，\" # e、\n",
        );
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn block_scalar_header_comments_are_untouched() {
        let source = "a: |  # 注、\n  本、\nb: >- # 注。\n  本。\nc: |\n  本、\n";
        let expected = "a: |  # 注、\n  本，\nb: >- # 注。\n  本．\nc: |\n  本，\n";
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn anchors_and_tags_are_untouched() {
        let source = "a: &錨、 値、\nb: *錨、\nc: !!str 値、\nd: &x !t 値、\ne: &y | # 注、\n  本、\nf: &z\n  値、\n";
        let expected = "a: &錨、 値，\nb: *錨、\nc: !!str 値，\nd: &x !t 値，\ne: &y | # 注、\n  本，\nf: &z\n  値，\n";
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn block_scalars_and_anchor_comments_with_any_line_breaks() {
        let source = concat!(
            "a: |\n  本、\n",
            "b: >- # 注、\n  本。\n  二。\n",
            "c: &x # 注、\n  値、\n",
            "d: &y # 注、\n  | # 注、\n  本、\n",
        );
        let expected = concat!(
            "a: |\n  本，\n",
            "b: >- # 注、\n  本．\n  二．\n",
            "c: &x # 注、\n  値，\n",
            "d: &y # 注、\n  | # 注、\n  本，\n",
        );
        for line_break in ["\n", "\r\n", "\r"] {
            let source = source.replace('\n', line_break);
            let expected = expected.replace('\n', line_break);
            assert_eq!(convert(&source, &[]), expected, "{line_break:?}");
        }
    }

    #[test]
    fn line_breaks() {
        assert_eq!(line_break("ab\r\ncd"), Some((2, 2)));
        assert_eq!(line_break("ab\rcd"), Some((2, 1)));
        assert_eq!(line_break("ab\ncd"), Some((2, 1)));
        assert_eq!(line_break("\r"), Some((0, 1)));
        assert_eq!(line_break("abc"), None);
    }

    #[test]
    fn comments_after_keys_without_values_are_untouched() {
        for source in [
            "tags: {論文, 下書き} # 公開前、要確認。\n",
            "a: {x: 1, 下書き } # 注、\n",
            "a: {\"x\"} # 注、\n",
            "a: {下書き, } # 注、\n",
            "a: {x: } # 注、\n",
            "a: # 注、\nb: 1\n",
            "a: \"\" # 注、\n",
            "a: | # 注、\nb: 1\n",
            "a: | # 注、\n",
            "a: > # 注、\n",
            "a: |+ # 注、\n\n",
            "a: &x | # 注、",
            "- >- # 注、\n",
        ] {
            assert_eq!(convert(source, &[]), source);
        }
        assert_eq!(
            convert("a: {x: 値、, 下書き} # 注、\nb: 次、\n", &[]),
            "a: {x: 値，, 下書き} # 注、\nb: 次，\n"
        );
    }

    #[test]
    fn many_comments_after_keys_without_values() {
        let comments = "# 注、\n".repeat(1_000);
        assert_eq!(
            convert(&format!("a: 値、\nb:\n{comments}c: [値、]\n"), &[]),
            format!("a: 値，\nb:\n{comments}c: [値，]\n")
        );
        assert_eq!(
            convert(&format!("a:\n{comments}  b: 値、\n"), &[]),
            format!("a:\n{comments}  b: 値，\n")
        );
    }

    #[test]
    fn comments_after_anchors_and_tags_are_untouched() {
        let source = concat!(
            "a: &x # 注、\n  値、\n",
            "b: !!str # 注、\n  値、\n",
            "c: &y\n  # 注、\n\n  # 注。\n  値、\n",
            "d: &z !t # 注、\n  # 注、\n  値、\n",
            "e: &w # 注、\n  | # 注、\n  本、\n",
            "f: &v # 注、\n  \"引用、\" # 注、\n",
            "g: &u # 注、\n",
            "h: 値、\n",
        );
        let expected = concat!(
            "a: &x # 注、\n  値，\n",
            "b: !!str # 注、\n  値，\n",
            "c: &y\n  # 注、\n\n  # 注。\n  値，\n",
            "d: &z !t # 注、\n  # 注、\n  値，\n",
            "e: &w # 注、\n  | # 注、\n  本，\n",
            "f: &v # 注、\n  \"引用，\" # 注、\n",
            "g: &u # 注、\n",
            "h: 値，\n",
        );
        assert_eq!(convert(source, &[]), expected);
    }

    #[test]
    fn excluded_top_level_keys() {
        let source = "slug: 題、\ntags: [一、]\nseo:\n  slug: 題、\ntitle: 題、\n";
        let expected = "slug: 題、\ntags: [一、]\nseo:\n  slug: 題，\ntitle: 題，\n";
        assert_eq!(convert(source, &["slug", "tags"]), expected);
    }

    #[test]
    fn excluded_key_with_nested_value() {
        let source = "seo:\n  title: 題、\nother: 題、\n";
        assert_eq!(
            convert(source, &["seo"]),
            "seo:\n  title: 題、\nother: 題，\n"
        );
    }

    #[test]
    fn complex_keys_are_not_converted() {
        let source = "? [鍵、]\n: 値、\n";
        assert_eq!(convert(source, &[]), "? [鍵、]\n: 値，\n");
    }

    #[test]
    fn non_scalar_key_after_excluded_key() {
        // The value after a complex or alias key does not inherit the
        // exclusion of the previous key.
        let source = "slug: a、\n? [k]\n: 値、\n";
        assert_eq!(convert(source, &["slug"]), "slug: a、\n? [k]\n: 値，\n");
        let source = "x: &k 鍵\nslug: a、\n*k : 値、\n";
        assert_eq!(
            convert(source, &["slug"]),
            "x: &k 鍵\nslug: a、\n*k : 値，\n"
        );
    }

    #[test]
    fn invalid_yaml_is_untouched() {
        assert_eq!(convert("a: [未閉じ、\n", &[]), "a: [未閉じ、\n");
    }

    #[test]
    fn invalid_yaml_is_reported() {
        let error = value_ranges("a: 1\nb:\n\t- x、\n", &[]).unwrap_err();
        assert_eq!(error.line, 3, "{error:?}");
        assert!(!error.message.is_empty());
        let error = value_ranges("a: 1\ndesc: a: b、\n", &[]).unwrap_err();
        assert_eq!(error.line, 2, "{error:?}");
        assert!(value_ranges("", &[]).unwrap().is_empty());
    }

    #[test]
    fn empty_source() {
        assert_eq!(convert("", &[]), "");
    }
}
