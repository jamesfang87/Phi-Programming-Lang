use chumsky::Parser as ChumskyParser;
use chumsky::prelude::*;

use crate::ast::{Ident, Literal, Pat, PatKind, Payload, PayloadField};

use crate::lexer::token::{Token, TokenKind};

use super::{BoxedP, Extra, Parser};

impl<'s> Parser<'s> {
    pub fn pattern_parser<'a>(&'a self) -> BoxedP<'a, Pat> {
        recursive(
            |pattern: Recursive<dyn ChumskyParser<'a, &'a [Token], Pat, Extra<'a>>>| {
                let pattern = pattern.boxed();
                choice((
                    self.pattern_wildcard_parser(),
                    self.pattern_literal_parser(),
                    self.pattern_tuple_parser(pattern.clone()),
                    self.pattern_variant_parser(pattern.clone()),
                    self.pattern_struct_parser(pattern),
                    self.pattern_rest_parser(),
                    self.pattern_binding_parser(),
                ))
                .labelled("a pattern")
                .separated_by(self.kind(TokenKind::Pipe))
                .at_least(1)
                .collect::<Vec<_>>()
                .map(|mut patterns: Vec<Pat>| {
                    if patterns.len() == 1 {
                        patterns.pop().expect("checked len == 1 above")
                    } else {
                        let first = patterns.first().expect("at least one pattern");
                        let last = patterns.last().expect("at least one pattern");
                        let span = first.span.merge(last.span);
                        Pat::new(self.session, PatKind::Or(patterns), span)
                    }
                })
            },
        )
        .boxed()
    }

    fn pattern_wildcard_parser<'a>(&'a self) -> BoxedP<'a, Pat> {
        self.kind(TokenKind::Wildcard)
            .map(|t: Token| Pat::new(self.session, PatKind::Wildcard, t.span))
            .boxed()
    }

    fn pattern_literal_parser<'a>(&'a self) -> BoxedP<'a, Pat> {
        choice((
            self.kind(TokenKind::Minus)
                .then(choice((
                    self.kind(TokenKind::IntLiteral).map(|token: Token| {
                        (Literal::negated_int(self.session, token), token.span)
                    }),
                    self.kind(TokenKind::FloatLiteral).map(|token: Token| {
                        (Literal::negated_float(self.session, token), token.span)
                    }),
                )))
                .map(|(minus, (literal, span))| (literal, minus.span.merge(span))),
            self.literal_parser(),
        ))
        .map(|(lit, span)| Pat::new(self.session, PatKind::Literal(lit), span))
        .boxed()
    }

    fn pattern_tuple_parser<'a>(&'a self, pattern: BoxedP<'a, Pat>) -> BoxedP<'a, Pat> {
        let single_element_tuple = self
            .kind(TokenKind::OpenParen)
            .then(pattern.clone())
            .then_ignore(self.kind(TokenKind::Comma))
            .then(self.kind(TokenKind::CloseParen))
            .map(|((open_tok, element), close_tok)| {
                Pat::new(
                    self.session,
                    PatKind::Tuple(vec![element]),
                    open_tok.span.merge(close_tok.span),
                )
            })
            .boxed();

        let tuple_or_group = self
            .kind(TokenKind::OpenParen)
            .then(
                pattern
                    .separated_by(self.kind(TokenKind::Comma))
                    .allow_trailing()
                    .collect::<Vec<_>>(),
            )
            .then(self.kind(TokenKind::CloseParen))
            .map(|((open_tok, mut pats), close_tok)| {
                if pats.len() == 1 {
                    pats.pop().expect("checked len == 1 above")
                } else {
                    Pat::new(
                        self.session,
                        PatKind::Tuple(pats),
                        open_tok.span.merge(close_tok.span),
                    )
                }
            })
            .boxed();

        choice((single_element_tuple, tuple_or_group)).boxed()
    }

    fn pattern_payload_field_parser<'a>(
        &'a self,
        pattern: BoxedP<'a, Pat>,
    ) -> BoxedP<'a, PayloadField<Pat>> {
        self.ident_parser()
            .then(self.kind(TokenKind::Colon).ignore_then(pattern).or_not())
            .map(|(name, value)| {
                let span = match &value {
                    Some(value) => name.span.merge(value.span),
                    None => name.span,
                };
                PayloadField {
                    id: self.session.next_node_id(),
                    name,
                    value,
                    span,
                }
            })
            .boxed()
    }

    fn pattern_variant_payload_parser<'a>(
        &'a self,
        pattern: BoxedP<'a, Pat>,
    ) -> BoxedP<'a, (Payload<Pat>, crate::driver::source::SrcSpan)> {
        choice((
            self.kind(TokenKind::OpenParen)
                .ignore_then(pattern.clone())
                .then(self.kind(TokenKind::CloseParen))
                .map(|(inner, close_tok)| (Payload::Single(Box::new(inner)), close_tok.span)),
            self.kind(TokenKind::OpenBrace)
                .ignore_then(
                    choice((
                        self.kind(TokenKind::ExclRange).map(|_| None),
                        self.pattern_payload_field_parser(pattern).map(Some),
                    ))
                    .separated_by(self.kind(TokenKind::Comma))
                    .allow_trailing()
                    .collect::<Vec<_>>(),
                )
                .then(self.kind(TokenKind::CloseBrace))
                .map(|(fields, close_tok)| {
                    let fields = fields.into_iter().flatten().collect();
                    (Payload::Record(fields), close_tok.span)
                }),
        ))
        .boxed()
    }

    fn pattern_variant_parser<'a>(&'a self, pattern: BoxedP<'a, Pat>) -> BoxedP<'a, Pat> {
        let payload = self.pattern_variant_payload_parser(pattern);
        self.kind(TokenKind::Period)
            .then(self.ident_parser())
            .then(payload.or_not())
            .map(|((dot_tok, variant), payload)| {
                let (payload, span) = match payload {
                    Some((payload, close_span)) => (payload, dot_tok.span.merge(close_span)),
                    None => (Payload::None, dot_tok.span.merge(variant.span)),
                };
                Pat::new(self.session, PatKind::Variant { variant, payload }, span)
            })
            .boxed()
    }

    fn pattern_struct_parser<'a>(&'a self, pattern: BoxedP<'a, Pat>) -> BoxedP<'a, Pat> {
        let item = choice((
            self.kind(TokenKind::ExclRange).map(|_| None),
            self.pattern_payload_field_parser(pattern).map(Some),
        ));

        self.path_parser()
            .then(
                self.kind(TokenKind::OpenBrace)
                    .ignore_then(
                        item.separated_by(self.kind(TokenKind::Comma))
                            .allow_trailing()
                            .collect::<Vec<_>>(),
                    )
                    .then(self.kind(TokenKind::CloseBrace)),
            )
            .map(|(path, (items, close_tok))| {
                let mut fields = Vec::new();
                let mut has_rest = false;
                for item in items {
                    match item {
                        Some(field) => fields.push(field),
                        None => has_rest = true,
                    }
                }
                let span = path.span().merge(close_tok.span);
                Pat::new(
                    self.session,
                    PatKind::Struct {
                        path,
                        fields,
                        has_rest,
                    },
                    span,
                )
            })
            .boxed()
    }

    fn pattern_rest_parser<'a>(&'a self) -> BoxedP<'a, Pat> {
        self.kind(TokenKind::ExclRange)
            .map(|t: Token| Pat::new(self.session, PatKind::Rest, t.span))
            .boxed()
    }

    fn pattern_binding_parser<'a>(&'a self) -> BoxedP<'a, Pat> {
        self.ident_parser()
            .map(|name: Ident| Pat::new(self.session, PatKind::Binding(name), name.span))
            .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Literal, PayloadField};
    use crate::testing::lex_src;

    fn single(payload: &Payload<Pat>) -> &Pat {
        match payload {
            Payload::Single(inner) => inner,
            other => panic!("expected a single payload, got {other:?}"),
        }
    }

    fn record(payload: &Payload<Pat>) -> &[PayloadField<Pat>] {
        match payload {
            Payload::Record(fields) => fields,
            other => panic!("expected a record payload, got {other:?}"),
        }
    }

    fn parse_pattern(src: &str) -> Pat {
        let (tokens, _) = lex_src(src);
        let parser = Parser::new(crate::testing::session());
        let (output, errors) = parser
            .pattern_parser()
            .parse(&tokens[..])
            .into_output_errors();
        assert!(
            errors.is_empty(),
            "unexpected parse errors for {src:?}: {errors:?}"
        );
        output.expect("expected a successfully parsed pattern")
    }

    #[test]
    fn parses_wildcard_pattern() {
        let pat = parse_pattern("_");
        assert!(matches!(pat.kind, PatKind::Wildcard));
    }

    #[test]
    fn parses_binding_pattern() {
        let pat = parse_pattern("x");
        match &pat.kind {
            PatKind::Binding(name) => assert_eq!(crate::testing::resolve(name.text), "x"),
            other => panic!("expected a binding pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_int_literal_pattern() {
        let pat = parse_pattern("42");
        assert!(matches!(pat.kind, PatKind::Literal(Literal::Int { .. })));
    }

    #[test]
    fn parses_float_literal_pattern() {
        let pat = parse_pattern("1.618");
        assert!(matches!(pat.kind, PatKind::Literal(Literal::Float { .. })));
    }

    #[test]
    fn parses_negative_number_patterns() {
        let integer = parse_pattern("-1");
        match &integer.kind {
            PatKind::Literal(Literal::Int { value, .. }) => {
                assert_eq!(crate::testing::resolve(*value), "-1");
            }
            other => panic!("expected a negative integer literal pattern, got {other:?}"),
        }

        let float = parse_pattern("-3.5");
        match &float.kind {
            PatKind::Literal(Literal::Float { value, .. }) => {
                assert_eq!(crate::testing::resolve(*value), "-3.5");
            }
            other => panic!("expected a negative float literal pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_string_literal_pattern() {
        let pat = parse_pattern(r#""hi""#);
        match &pat.kind {
            PatKind::Literal(Literal::Str(sym)) => assert_eq!(crate::testing::resolve(*sym), "hi"),
            other => panic!("expected a string literal pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_char_literal_pattern() {
        let pat = parse_pattern("'a'");
        assert!(matches!(pat.kind, PatKind::Literal(Literal::Char('a'))));
    }

    #[test]
    fn parses_bool_literal_patterns() {
        let pat = parse_pattern("true");
        assert!(matches!(pat.kind, PatKind::Literal(Literal::Bool(true))));

        let pat = parse_pattern("false");
        assert!(matches!(pat.kind, PatKind::Literal(Literal::Bool(false))));
    }

    #[test]
    fn parses_bare_variant_pattern() {
        let pat = parse_pattern(".rectangle");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "rectangle");
                assert!(matches!(payload, Payload::None));
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_variant_pattern_with_single_payload() {
        let pat = parse_pattern(".circle(r)");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "circle");
                match &single(payload).kind {
                    PatKind::Binding(name) => assert_eq!(crate::testing::resolve(name.text), "r"),
                    other => panic!("expected a binding, got {other:?}"),
                }
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_variant_pattern_with_tuple_payload() {
        let pat = parse_pattern(".parallelogram((b, h))");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "parallelogram");
                match &single(payload).kind {
                    PatKind::Tuple(elems) => assert_eq!(elems.len(), 2),
                    other => panic!("expected a tuple pattern, got {other:?}"),
                }
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_variant_pattern_with_nested_payload() {
        let pat = parse_pattern(".some(.ok(x))");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "some");
                match &single(payload).kind {
                    PatKind::Variant { variant, .. } => {
                        assert_eq!(crate::testing::resolve(variant.text), "ok")
                    }
                    other => panic!("expected a nested variant pattern, got {other:?}"),
                }
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_variant_pattern_with_record_payload() {
        let pat = parse_pattern(".square { l: inner, w }");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "square");
                let fields = record(payload);
                assert_eq!(fields.len(), 2);
                assert_eq!(crate::testing::resolve(fields[0].name.text), "l");
                match &fields[0].value.as_ref().expect("`l:` has a pattern").kind {
                    PatKind::Binding(name) => {
                        assert_eq!(crate::testing::resolve(name.text), "inner")
                    }
                    other => panic!("expected a binding, got {other:?}"),
                }
                assert_eq!(crate::testing::resolve(fields[1].name.text), "w");
                assert!(fields[1].value.is_none());
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn bare_pascal_case_identifier_is_a_binding() {
        let pat = parse_pattern("Rectangle");
        match &pat.kind {
            PatKind::Binding(name) => assert_eq!(crate::testing::resolve(name.text), "Rectangle"),
            other => panic!("expected a binding pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_tuple_pattern() {
        let pat = parse_pattern("(x, y)");
        match &pat.kind {
            PatKind::Tuple(pats) => {
                assert_eq!(pats.len(), 2);
                assert!(matches!(pats[0].kind, PatKind::Binding(_)));
                assert!(matches!(pats[1].kind, PatKind::Binding(_)));
            }
            other => panic!("expected a tuple pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_nested_tuple_pattern() {
        let pat = parse_pattern("(a, (b, c))");
        match &pat.kind {
            PatKind::Tuple(pats) => {
                assert_eq!(pats.len(), 2);
                assert!(matches!(pats[0].kind, PatKind::Binding(_)));
                match &pats[1].kind {
                    PatKind::Tuple(inner) => {
                        assert_eq!(inner.len(), 2);
                        assert!(matches!(inner[0].kind, PatKind::Binding(_)));
                        assert!(matches!(inner[1].kind, PatKind::Binding(_)));
                    }
                    other => panic!("expected a nested tuple pattern, got {other:?}"),
                }
            }
            other => panic!("expected a tuple pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_tuple_pattern_with_variant_and_wildcard_elements() {
        let pat = parse_pattern("(.circle(r), _)");
        match &pat.kind {
            PatKind::Tuple(pats) => {
                assert_eq!(pats.len(), 2);
                match &pats[0].kind {
                    PatKind::Variant { variant, payload } => {
                        assert_eq!(crate::testing::resolve(variant.text), "circle");
                        assert!(matches!(payload, Payload::Single(_)));
                    }
                    other => panic!("expected a variant pattern, got {other:?}"),
                }
                assert!(matches!(pats[1].kind, PatKind::Wildcard));
            }
            other => panic!("expected a tuple pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_parenthesized_pattern_as_the_inner_pattern() {
        let pat = parse_pattern("(x)");
        assert!(
            matches!(pat.kind, PatKind::Binding(_)),
            "expected `(x)` to parse as a binding, got {pat:?}"
        );
    }

    #[test]
    fn parses_record_variant_pattern_with_rest() {
        let pat = parse_pattern(".square { l, .. }");
        match &pat.kind {
            PatKind::Variant { variant, payload } => {
                assert_eq!(crate::testing::resolve(variant.text), "square");
                let fields = record(payload);
                assert_eq!(fields.len(), 1);
                assert_eq!(crate::testing::resolve(fields[0].name.text), "l");
            }
            other => panic!("expected a variant pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_struct_pattern_with_named_fields_and_rest() {
        let pat = parse_pattern("Point { x, y: other, .. }");
        match &pat.kind {
            PatKind::Struct {
                path,
                fields,
                has_rest,
            } => {
                assert_eq!(crate::testing::resolve(path.segments[0].text), "Point");
                assert!(has_rest);
                assert_eq!(fields.len(), 2);
                assert_eq!(crate::testing::resolve(fields[0].name.text), "x");
                assert!(fields[0].value.is_none());
                assert_eq!(crate::testing::resolve(fields[1].name.text), "y");
                match &fields[1].value.as_ref().expect("`y:` has a pattern").kind {
                    PatKind::Binding(name) => {
                        assert_eq!(crate::testing::resolve(name.text), "other")
                    }
                    other => panic!("expected a binding, got {other:?}"),
                }
            }
            other => panic!("expected a struct pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_struct_pattern_with_only_rest() {
        let pat = parse_pattern("Point { .. }");
        match &pat.kind {
            PatKind::Struct {
                fields, has_rest, ..
            } => {
                assert!(fields.is_empty());
                assert!(has_rest);
            }
            other => panic!("expected a struct pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_tuple_pattern_with_rest() {
        let pat = parse_pattern("(head, .., tail)");
        match &pat.kind {
            PatKind::Tuple(elems) => {
                assert_eq!(elems.len(), 3);
                assert!(matches!(elems[0].kind, PatKind::Binding(_)));
                assert!(matches!(elems[1].kind, PatKind::Rest));
                assert!(matches!(elems[2].kind, PatKind::Binding(_)));
            }
            other => panic!("expected a tuple pattern, got {other:?}"),
        }
    }

    #[test]
    fn parses_rest_pattern() {
        let pat = parse_pattern("..");
        assert!(matches!(pat.kind, PatKind::Rest));
    }
}
