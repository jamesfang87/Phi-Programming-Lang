use super::*;
use crate::driver::source::SrcSpan;
use crate::lexer::literal;
use crate::lexer::token::Token;
use crate::session::Session;

impl Expr {
    pub fn new(session: &Session, kind: ExprKind, span: SrcSpan) -> Self {
        Expr {
            id: session.next_node_id(),
            kind,
            span,
        }
    }

    /// Builds the `Some(..)`/`None` variant expr for one bound of a desugared range.
    pub fn range_bound_variant(session: &Session, bound: Option<Expr>, span: SrcSpan) -> Expr {
        let (name, payload) = match bound {
            Some(value) => ("some", Payload::Single(Box::new(value))),
            None => ("none", Payload::None),
        };
        Expr {
            id: session.next_node_id(),
            kind: ExprKind::Variant {
                variant: Ident {
                    text: session.intern(name),
                    span,
                },
                payload,
            },
            span,
        }
    }

    pub fn binary(
        session: &Session,
        lhs: Expr,
        ((op, _op_span), rhs): ((BinaryOp, SrcSpan), Expr),
    ) -> Self {
        let span = lhs.span.merge(rhs.span);
        Expr::new(
            session,
            ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        )
    }
}

impl Literal {
    pub fn int(session: &Session, tok: Token) -> Literal {
        let (value, suffix) = numeric_literal_parts(session, tok);
        Literal::Int {
            value: session.intern(&literal::normalize_integer(&value)),
            suffix,
        }
    }

    pub fn negated_int(session: &Session, tok: Token) -> Literal {
        let (value, suffix) = numeric_literal_parts(session, tok);
        let value = literal::normalize_integer(&value);
        Literal::Int {
            value: session.intern(&format!("-{value}")),
            suffix,
        }
    }

    pub fn float(session: &Session, tok: Token) -> Literal {
        let (value, suffix) = numeric_literal_parts(session, tok);
        Literal::Float {
            value: session.intern(&value),
            suffix,
        }
    }

    pub fn negated_float(session: &Session, tok: Token) -> Literal {
        let (value, suffix) = numeric_literal_parts(session, tok);
        Literal::Float {
            value: session.intern(&format!("-{value}")),
            suffix,
        }
    }

    pub fn string(session: &Session, tok: Token) -> Literal {
        let text = tok.text(session);
        let value = match literal::raw_string_inner(&text) {
            Some(inner) => inner,
            None => {
                let inner = quoted_inner(&text, '"');
                literal::decode_escapes(&inner)
            }
        };
        Literal::Str(session.intern(&value))
    }

    pub fn char(session: &Session, tok: Token) -> Literal {
        let inner = quoted_inner(&tok.text(session), '\'');
        let ch = literal::decode_escapes(&inner)
            .chars()
            .next()
            .unwrap_or('\0');
        Literal::Char(ch)
    }
}

fn numeric_literal_parts(session: &Session, tok: Token) -> (String, Option<Symbol>) {
    let text = tok.text(session);
    let (value, suffix) = literal::split_suffix(&text);
    let value = literal::strip_digit_separators(value);
    (value, suffix.map(|suffix| session.intern(suffix)))
}

fn quoted_inner(text: &str, quote: char) -> Vec<char> {
    text.strip_prefix(quote)
        .map(|rest| rest.strip_suffix(quote).unwrap_or(rest))
        .unwrap_or(text)
        .chars()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric_token(text: &str) -> Token {
        let (tokens, _) = crate::testing::lex_src(text);
        tokens[0]
    }

    #[test]
    fn a_negated_integer_literal_keeps_its_suffix_and_adds_a_minus() {
        let literal = Literal::negated_int(crate::testing::session(), numeric_token("42_i64"));

        let Literal::Int { value, suffix } = literal else {
            panic!("expected an integer literal");
        };
        assert_eq!(crate::testing::resolve(value), "-42");
        assert_eq!(suffix.map(crate::testing::resolve).as_deref(), Some("i64"));
    }

    #[test]
    fn a_negated_float_literal_keeps_its_suffix_and_adds_a_minus() {
        let literal = Literal::negated_float(crate::testing::session(), numeric_token("1.5_f32"));

        let Literal::Float { value, suffix } = literal else {
            panic!("expected a float literal");
        };
        assert_eq!(crate::testing::resolve(value), "-1.5");
        assert_eq!(suffix.map(crate::testing::resolve).as_deref(), Some("f32"));
    }

    #[test]
    fn radix_integer_literals_are_normalized_to_decimal() {
        for (src, expected) in [("0xff", "255"), ("0b1010", "10"), ("0o755", "493")] {
            let literal = Literal::int(crate::testing::session(), numeric_token(src));
            let Literal::Int { value, suffix } = literal else {
                panic!("expected an integer literal");
            };
            assert_eq!(crate::testing::resolve(value), expected, "for {src:?}");
            assert!(suffix.is_none(), "for {src:?}");
        }

        let literal = Literal::int(crate::testing::session(), numeric_token("0xff_u8"));
        let Literal::Int { value, suffix } = literal else {
            panic!("expected an integer literal");
        };
        assert_eq!(crate::testing::resolve(value), "255");
        assert_eq!(suffix.map(crate::testing::resolve).as_deref(), Some("u8"));
    }

    #[test]
    fn raw_string_literals_do_not_decode_escapes() {
        let (tokens, diagnostics) = crate::testing::lex_src(r#"r"a\nb""#);
        assert_eq!(diagnostics, 0);
        let literal = Literal::string(crate::testing::session(), tokens[0]);
        let Literal::Str(value) = literal else {
            panic!("expected a string literal");
        };
        assert_eq!(crate::testing::resolve(value), "a\\nb");
    }
}
