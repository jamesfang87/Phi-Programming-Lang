use crate::driver::source::SrcSpan;
use crate::lexer::literal::is_escape;
use crate::lexer::token::{KEYWORDS, Token, TokenKind};
use crate::session::Session;

pub mod describe;
pub mod literal;
pub mod token;

pub struct Lexer<'a> {
    session: &'a Session,

    /// [`Lexer::src`] is a slice of the file's characters.
    src: &'a [char],

    /// [`Lexer::file_offset`] allows the [`Lexer`] to produce global
    /// [`SrcSpan`]s for the [`Token`] stream it outputs.
    file_offset: usize,

    /// [`Lexer::cursor`] is the current position in [`Lexer::src`].
    cursor: usize,

    lexeme_pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(session: &'a Session, src_text: &'a [char], file_offset: usize) -> Lexer<'a> {
        Lexer {
            session,
            src: src_text,
            file_offset,
            cursor: 0,
            lexeme_pos: 0,
        }
    }

    /// Scans the source and returns its tokens as one list.
    pub fn tokenize(&mut self) -> Vec<Token> {
        let mut token_stream = Vec::new();

        loop {
            self.skip_trivia();
            if self.at_eof() {
                break;
            }

            self.lexeme_pos = self.cursor;
            if let Some(token) = self.scan() {
                token_stream.push(token);
            }
        }

        token_stream
    }

    fn scan(&mut self) -> Option<Token> {
        match self.eat() {
            '(' => Some(self.make_token(TokenKind::OpenParen)),
            ')' => Some(self.make_token(TokenKind::CloseParen)),
            '{' => Some(self.make_token(TokenKind::OpenBrace)),
            '}' => Some(self.make_token(TokenKind::CloseBrace)),
            '[' => Some(self.make_token(TokenKind::OpenBracket)),
            ']' => Some(self.make_token(TokenKind::CloseBracket)),
            ',' => Some(self.make_token(TokenKind::Comma)),
            ';' => Some(self.make_token(TokenKind::Semicolon)),

            '.' => {
                if self.eat_if('.').is_some() {
                    if self.eat_if('=').is_some() {
                        Some(self.make_token(TokenKind::InclRange))
                    } else {
                        Some(self.make_token(TokenKind::ExclRange))
                    }
                } else {
                    Some(self.make_token(TokenKind::Period))
                }
            }
            ':' => {
                if self.eat_if(':').is_some() {
                    Some(self.make_token(TokenKind::DoubleColon))
                } else {
                    Some(self.make_token(TokenKind::Colon))
                }
            }

            '+' => {
                if self.eat_if('=').is_some() {
                    Some(self.make_token(TokenKind::PlusEquals))
                } else {
                    Some(self.make_token(TokenKind::Plus))
                }
            }
            '-' => {
                if self.eat_if('>').is_some() {
                    Some(self.make_token(TokenKind::Arrow))
                } else if self.eat_if('=').is_some() {
                    Some(self.make_token(TokenKind::MinusEquals))
                } else {
                    Some(self.make_token(TokenKind::Minus))
                }
            }
            '*' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::MulEquals
                } else {
                    TokenKind::Star
                };
                Some(self.make_token(kind))
            }
            '/' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::DivEquals
                } else {
                    TokenKind::Slash
                };
                Some(self.make_token(kind))
            }
            '%' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::ModEquals
                } else {
                    TokenKind::Percent
                };
                Some(self.make_token(kind))
            }
            '!' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::BangEquals
                } else {
                    TokenKind::Bang
                };
                Some(self.make_token(kind))
            }
            '=' => {
                if self.eat_if('>').is_some() {
                    Some(self.make_token(TokenKind::FatArrow))
                } else if self.eat_if('=').is_some() {
                    Some(self.make_token(TokenKind::DoubleEquals))
                } else {
                    Some(self.make_token(TokenKind::Equals))
                }
            }
            '<' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::LessEqual
                } else {
                    TokenKind::OpenAngle
                };
                Some(self.make_token(kind))
            }
            '>' => {
                let kind = if self.eat_if('=').is_some() {
                    TokenKind::GreaterEqual
                } else {
                    TokenKind::CloseAngle
                };
                Some(self.make_token(kind))
            }
            '&' => {
                if self.eat_if('&').is_some() {
                    Some(self.make_token(TokenKind::DoubleAmp))
                } else {
                    Some(self.make_token(TokenKind::Amp))
                }
            }
            '|' => {
                if self.eat_if('|').is_some() {
                    Some(self.make_token(TokenKind::DoublePipe))
                } else {
                    Some(self.make_token(TokenKind::Pipe))
                }
            }
            '?' => Some(self.make_token(TokenKind::Try)),
            '_' => {
                // A lone `_` is the wildcard token, but `_foo` is an identifier. Thus we check
                // the next character before deciding which one this is.
                if is_ident_continue(self.peek()) {
                    Some(self.lex_identifier_or_kw())
                } else {
                    Some(self.make_token(TokenKind::Wildcard))
                }
            }

            '"' => Some(self.lex_string()),
            '\'' => Some(self.lex_label_or_char()),
            'r' if self.starts_raw_string() => Some(self.lex_raw_string()),

            c => {
                if is_ident_start(c) {
                    Some(self.lex_identifier_or_kw())
                } else if c.is_ascii_digit() {
                    Some(self.lex_number())
                } else {
                    self.error(format!("unexpected character '{}'", c));
                    // The bad character is already consumed; `tokenize` skips the trivia after
                    // it and scans on, so a single stray byte does not stop the whole file
                    // from being lexed.
                    None
                }
            }
        }
    }

    /// Returns the current character without consuming it. Returns `'\0'` at end of input.
    fn peek(&self) -> char {
        self.src.get(self.cursor).copied().unwrap_or('\0')
    }

    /// Returns the character after the current one, without consuming anything. Returns `'\0'`
    /// at or past end of input.
    fn peek_next(&self) -> char {
        self.src.get(self.cursor + 1).copied().unwrap_or('\0')
    }

    /// Consumes and returns the current character.
    fn eat(&mut self) -> char {
        if self.at_eof() {
            return '\0';
        }
        let temp = self.src[self.cursor];
        self.cursor += 1;
        temp
    }

    /// Consumes the current character if it equals `expected`, and returns it. Returns `None`
    /// without consuming anything otherwise.
    fn eat_if(&mut self, expected: char) -> Option<char> {
        if self.at_eof() || self.peek() != expected {
            None
        } else {
            self.cursor += 1;
            Some(expected)
        }
    }

    fn at_eof(&self) -> bool {
        self.cursor >= self.src.len()
    }

    /// Builds a token of `kind` whose span covers everything consumed since `lexeme_pos` was
    /// last set. Callers must set `lexeme_pos` to the cursor at the start of each lexeme.
    fn make_token(&self, kind: TokenKind) -> Token {
        Token {
            kind,
            span: SrcSpan::new(
                self.file_offset + self.lexeme_pos,
                self.file_offset + self.cursor,
            ),
        }
    }

    fn lex_number(&mut self) -> Token {
        let starts_with_zero = self.src.get(self.lexeme_pos) == Some(&'0');
        let radix = if starts_with_zero {
            match self.peek() {
                'x' | 'X' => Some(16),
                'b' | 'B' => Some(2),
                'o' | 'O' => Some(8),
                _ => None,
            }
        } else {
            None
        };

        if let Some(radix) = radix {
            self.eat();
            if self.eat_radix_digit_run(radix) == 0 {
                self.error(format!(
                    "expected at least one base-{radix} digit after the prefix"
                ));
            }
            self.eat_number_suffix();
            return self.make_token(TokenKind::IntLiteral);
        }

        self.eat_digit_run();

        // A `.` only starts a fractional part if a digit follows it. Thus `1.` lexes as an int
        // literal followed by a separate `.` token, rather than an incomplete float.
        let mut is_float = if self.peek() == '.' && self.peek_next().is_ascii_digit() {
            self.eat();
            self.eat_digit_run();
            true
        } else {
            false
        };

        if self.exponent_follows() {
            self.eat();
            if matches!(self.peek(), '+' | '-') {
                self.eat();
            }
            self.eat_digit_run();
            is_float = true;
        }

        self.eat_number_suffix();

        self.make_token(if is_float {
            TokenKind::FloatLiteral
        } else {
            TokenKind::IntLiteral
        })
    }

    /// Consumes a sequence of ASCII digits
    fn eat_digit_run(&mut self) {
        while self.peek().is_ascii_digit()
            || (self.peek() == '_' && self.peek_next().is_ascii_digit())
        {
            self.eat();
        }
    }

    fn eat_radix_digit_run(&mut self, radix: u32) -> usize {
        let mut digits = 0;
        loop {
            if is_digit_for_radix(self.peek(), radix) {
                self.eat();
                digits += 1;
            } else if self.peek() == '_' && is_digit_for_radix(self.peek_next(), radix) {
                self.eat();
            } else {
                break;
            }
        }
        digits
    }

    fn eat_number_suffix(&mut self) {
        if self.peek() == '_' && self.peek_next().is_ascii_alphabetic() {
            self.eat();
            while self.peek().is_ascii_alphanumeric() {
                self.eat();
            }
        }
    }

    fn exponent_follows(&self) -> bool {
        if !matches!(self.peek(), 'e' | 'E') {
            return false;
        }
        let mut index = self.cursor + 1;
        if self.src.get(index).is_some_and(|c| *c == '+' || *c == '-') {
            index += 1;
        }
        self.src.get(index).is_some_and(|c| c.is_ascii_digit())
    }

    fn starts_raw_string(&self) -> bool {
        let mut index = self.cursor;
        while self.src.get(index) == Some(&'#') {
            index += 1;
        }
        self.src.get(index) == Some(&'"')
    }

    fn lex_raw_string(&mut self) -> Token {
        let mut hashes = 0;
        while self.eat_if('#').is_some() {
            hashes += 1;
        }
        if self.eat_if('"').is_none() {
            self.error("expected `\"` after the raw string prefix");
            return self.make_token(TokenKind::StrLiteral);
        }

        loop {
            if self.at_eof() {
                self.error("unterminated raw string literal");
                return self.make_token(TokenKind::StrLiteral);
            }
            if self.peek() == '"' && self.raw_string_terminates(hashes) {
                self.eat();
                for _ in 0..hashes {
                    self.eat();
                }
                return self.make_token(TokenKind::StrLiteral);
            }
            self.eat();
        }
    }

    fn raw_string_terminates(&self, hashes: usize) -> bool {
        (0..hashes).all(|offset| self.src.get(self.cursor + 1 + offset) == Some(&'#'))
    }

    fn lex_identifier_or_kw(&mut self) -> Token {
        while is_ident_continue(self.peek()) {
            self.eat();
        }

        let ident: String = self.src[self.lexeme_pos..self.cursor].iter().collect();

        let kind = KEYWORDS
            .iter()
            .find(|(spelling, _)| *spelling == ident.as_str())
            .map_or(TokenKind::Identifier, |&(_, kind)| kind);

        self.make_token(kind)
    }

    // The opening quote is already consumed by `scan`.
    fn lex_string(&mut self) -> Token {
        loop {
            if self.at_eof() || self.peek() == '"' {
                break;
            }

            if self.peek() == '\\' {
                self.eat();
                self.lex_escape_seq();
                continue;
            }

            self.eat();
        }

        if self.at_eof() {
            self.error("unterminated string literal");
            return self.make_token(TokenKind::StrLiteral);
        }

        self.eat(); // the closing quote
        self.make_token(TokenKind::StrLiteral)
    }

    // The opening quote is already consumed by `scan`.
    fn lex_label_or_char(&mut self) -> Token {
        if is_ident_start(self.peek()) {
            let identifier_start = self.cursor;
            while is_ident_continue(self.peek()) {
                self.eat();
            }
            if self.peek() != '\'' {
                return self.make_token(TokenKind::Label);
            }
            self.cursor = identifier_start;
        }
        self.lex_char()
    }

    // The opening quote is already consumed by `scan`.
    fn lex_char(&mut self) -> Token {
        // `''` has no content, so we check for the closing quote before reading a character.
        if self.peek() == '\'' {
            self.eat();
            self.error("empty character literal");
            return self.make_token(TokenKind::CharLiteral);
        }

        let mut unknown_escape = false;
        if self.peek() != '\\' {
            self.eat();
        } else {
            self.eat();
            unknown_escape = !self.lex_escape_seq();
        }

        if self.peek() == '\'' {
            self.eat();
            self.make_token(TokenKind::CharLiteral)
        } else if self.at_eof() || self.peek() == '\n' || self.peek() == ';' {
            self.error("unterminated character literal");
            self.make_token(TokenKind::CharLiteral)
        } else {
            while !self.at_eof() && self.peek() != '\'' {
                self.eat();
            }
            if self.peek() == '\'' {
                self.eat();
            }
            if !unknown_escape {
                self.error("character literal contains too many characters");
            }
            self.make_token(TokenKind::CharLiteral)
        }
    }

    fn lex_escape_seq(&mut self) -> bool {
        if self.at_eof() {
            return false;
        }

        let escaped = self.eat();
        let known = match escaped {
            'x' => self.lex_hex_escape(),
            'u' => self.lex_unicode_escape(),
            _ => is_escape(escaped),
        };
        if !known && !matches!(escaped, 'x' | 'u') {
            self.error(format!("unknown escape sequence `\\{escaped}`"));
        }
        known
    }

    fn lex_hex_escape(&mut self) -> bool {
        let mut digits = 0;
        while digits < 2 && self.peek().is_ascii_hexdigit() {
            self.eat();
            digits += 1;
        }
        if digits == 2 {
            true
        } else {
            self.error("invalid hex escape: expected exactly two hex digits");
            false
        }
    }

    fn lex_unicode_escape(&mut self) -> bool {
        if self.eat_if('{').is_none() {
            self.error("invalid unicode escape: expected `{`");
            return false;
        }

        let mut value = 0u32;
        let mut digits = 0usize;
        let mut too_many_digits = false;
        while let Some(digit) = self.peek().to_digit(16) {
            if digits < 6 {
                value = value * 16 + digit;
            } else {
                too_many_digits = true;
            }
            digits += 1;
            self.eat();
        }
        let closed = self.eat_if('}').is_some();

        let valid = closed
            && (1..=6).contains(&digits)
            && !too_many_digits
            && char::from_u32(value).is_some();
        if !valid {
            self.error("invalid unicode escape: expected one to six hex digits in `\\u{...}`");
        }
        valid
    }

    /// Record a diagnostic pointing at the span of the lexeme currently being scanned.
    fn error(&self, message: impl Into<String>) {
        let span = SrcSpan::new(
            self.file_offset + self.lexeme_pos,
            self.file_offset + self.cursor,
        );
        self.session.error(message, span);
    }

    /// Consumes whitespace and comments.
    fn skip_trivia(&mut self) {
        loop {
            if self.peek().is_ascii_whitespace() {
                self.eat();
                continue;
            }

            // Line comment: `//...`
            if self.peek() == '/' && self.peek_next() == '/' {
                self.eat();
                self.eat();
                while !self.at_eof() && self.peek() != '\n' {
                    self.eat();
                }
                continue;
            }

            // Block comment: `/* ... */`, which may nest.
            if self.peek() == '/' && self.peek_next() == '*' {
                self.lexeme_pos = self.cursor;
                self.eat();
                self.eat();
                let mut depth = 1;
                loop {
                    if self.at_eof() {
                        self.error("unterminated block comment");
                        break;
                    }

                    if self.peek() == '/' && self.peek_next() == '*' {
                        self.eat();
                        self.eat();
                        depth += 1;
                        continue;
                    }

                    if self.peek() == '*' && self.peek_next() == '/' {
                        self.eat();
                        self.eat();
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    self.eat();
                }
                continue;
            }

            break;
        }
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_digit_for_radix(c: char, radix: u32) -> bool {
    c.is_digit(radix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Diagnostic;
    use crate::lexer::describe::Descriptor;

    fn lex(src: &str) -> (Vec<Token>, Vec<Diagnostic>) {
        crate::testing::clear_diagnostics();
        let chars: Vec<char> = src.chars().collect();
        let tokens = Lexer::new(crate::testing::session(), &chars, 0).tokenize();
        (tokens, crate::testing::diagnostics())
    }

    #[test]
    fn tokenizes_valid_source_without_diagnostics() {
        let (tokens, diagnostics) = lex("let x = 1 + 2;\n");
        assert!(diagnostics.is_empty());
        assert_eq!(
            tokens.iter().map(|t| &t.kind).collect::<Vec<_>>(),
            vec![
                &TokenKind::LetKw,
                &TokenKind::Identifier,
                &TokenKind::Equals,
                &TokenKind::IntLiteral,
                &TokenKind::Plus,
                &TokenKind::IntLiteral,
                &TokenKind::Semicolon,
            ]
        );
    }

    #[test]
    fn reports_unterminated_string() {
        let (_, diagnostics) = lex("\"never closed");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unterminated string"));
    }

    #[test]
    fn reports_unterminated_block_comment() {
        let (_, diagnostics) = lex("/* never closed");
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .message
                .contains("unterminated block comment")
        );
    }

    #[test]
    fn reports_empty_char_literal() {
        let (tokens, diagnostics) = lex("''");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("empty character literal"));
        assert_eq!(tokens[0].kind, TokenKind::CharLiteral);
    }

    #[test]
    fn reports_unexpected_character_and_recovers() {
        let (tokens, diagnostics) = lex("@ 1");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unexpected character '@'"));
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::IntLiteral);
    }

    fn only_diagnostic(src: &str) -> Diagnostic {
        let (_, raised) = lex(src);
        assert_eq!(raised.len(), 1, "expected exactly one diagnostic");
        raised.into_iter().next().unwrap()
    }

    #[test]
    fn reports_unknown_string_escape() {
        let diagnostic = only_diagnostic(r#""a\qb""#);
        assert!(diagnostic.message.contains("unknown escape sequence `\\q`"));
    }

    #[test]
    fn reports_unknown_char_escape() {
        let diagnostic = only_diagnostic(r"'\q'");
        assert!(diagnostic.message.contains("unknown escape sequence `\\q`"));
    }

    #[test]
    fn accepts_every_escape_the_literal_decoder_handles() {
        for &(escaped, _) in crate::lexer::literal::ESCAPES {
            let src = format!(r#""\{escaped}""#);
            let (tokens, diagnostics) = lex(&src);
            assert!(diagnostics.is_empty(), "for {escaped:?}: {diagnostics:?}");
            assert_eq!(tokens.len(), 1);
            assert_eq!(tokens[0].kind, TokenKind::StrLiteral);
        }
    }

    #[test]
    fn a_file_ending_in_a_bad_character_gains_no_phantom_token() {
        let (tokens, diagnostics) = lex("fun main() {} @");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            tokens.iter().map(|t| &t.kind).collect::<Vec<_>>(),
            vec![
                &TokenKind::FunKw,
                &TokenKind::Identifier,
                &TokenKind::OpenParen,
                &TokenKind::CloseParen,
                &TokenKind::OpenBrace,
                &TokenKind::CloseBrace,
            ]
        );
    }

    fn kinds(src: &str) -> Vec<TokenKind> {
        let (tokens, diagnostics) = lex(src);
        assert!(
            diagnostics.is_empty(),
            "unexpected diagnostics for {src:?}: {diagnostics:?}"
        );
        tokens.into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn every_keyword_round_trips_through_its_own_token_kind() {
        for (spelling, kind) in KEYWORDS {
            assert_eq!(kinds(spelling), vec![*kind], "lexing {spelling:?}");
            assert_eq!(
                Descriptor::from_token_kind(*kind).name(),
                *spelling,
                "for {kind:?}"
            );
        }
    }

    #[test]
    fn keywords_use_maximal_munch_not_prefix_match() {
        assert_eq!(kinds("structure"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("iffy"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("forever"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("i32x"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("in_range"), vec![TokenKind::Identifier]);
    }

    #[test]
    fn wildcard_vs_identifier() {
        assert_eq!(kinds("_"), vec![TokenKind::Wildcard]);
        assert_eq!(kinds("_foo"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("foo_bar_1"), vec![TokenKind::Identifier]);
    }

    #[test]
    fn tokenizes_integers_and_floats() {
        assert_eq!(kinds("42"), vec![TokenKind::IntLiteral]);
        assert_eq!(kinds("3.14"), vec![TokenKind::FloatLiteral]);
        assert_eq!(kinds("0.0"), vec![TokenKind::FloatLiteral]);
    }

    #[test]
    fn tokenizes_float_exponents() {
        for src in [
            "1e6", "1E6", "1e+6", "1e-6", "1.5e-3", "1.5E+3", "1_0e3", "1e6_f64",
        ] {
            assert_eq!(kinds(src), vec![TokenKind::FloatLiteral], "lexing {src:?}");
        }
    }

    #[test]
    fn an_incomplete_exponent_does_not_swallow_the_e() {
        assert_eq!(
            kinds("1e"),
            vec![TokenKind::IntLiteral, TokenKind::Identifier]
        );
        assert_eq!(
            kinds("1e+"),
            vec![
                TokenKind::IntLiteral,
                TokenKind::Identifier,
                TokenKind::Plus
            ]
        );
    }

    #[test]
    fn tokenizes_radix_integer_literals() {
        for src in [
            "0xff",
            "0XFF",
            "0b1010",
            "0B1010",
            "0o755",
            "0O755",
            "0xff_ff",
            "0b1010_0101",
            "0o7_5_5",
            "0x_ff",
            "0xff_u8",
            "0b1010_i32",
            "0o755_i64",
        ] {
            let (tokens, diagnostics) = lex(src);
            assert!(diagnostics.is_empty(), "unexpected diagnostics for {src:?}");
            assert_eq!(
                tokens.iter().map(|t| t.kind).collect::<Vec<_>>(),
                vec![TokenKind::IntLiteral],
                "lexing {src:?}"
            );
            assert_eq!(
                tokens[0].span.as_tuple(),
                (0, src.chars().count()),
                "the full radix literal should be one token for {src:?}"
            );
        }
    }

    #[test]
    fn radix_prefix_without_digits_is_reported() {
        for src in ["0x", "0b", "0o"] {
            let (tokens, diagnostics) = lex(src);
            assert_eq!(diagnostics.len(), 1, "for {src:?}");
            assert!(
                diagnostics[0].message.contains("base-"),
                "for {src:?}: {}",
                diagnostics[0].message
            );
            assert_eq!(tokens[0].kind, TokenKind::IntLiteral);
        }
    }

    #[test]
    fn raw_strings_do_not_process_escapes() {
        let (tokens, diagnostics) = lex(r#"r"a\nb""#);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);

        let (tokens, diagnostics) = lex(r##"r#"he said "hi""#"##);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);

        let (tokens, diagnostics) = lex(r###"r##"a"#b"##"###);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);
    }

    #[test]
    fn reports_unterminated_raw_string() {
        let (tokens, diagnostics) = lex(r##"r#"never closed""##);
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .message
                .contains("unterminated raw string literal")
        );
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);
    }

    #[test]
    fn tokenizes_hex_and_unicode_escapes() {
        let (tokens, diagnostics) = lex(r#""\x41\u{1F600}""#);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);

        assert_eq!(kinds(r"'\x41'"), vec![TokenKind::CharLiteral]);
        assert_eq!(kinds(r"'\u{1F600}'"), vec![TokenKind::CharLiteral]);
    }

    #[test]
    fn reports_invalid_hex_and_unicode_escapes() {
        for src in [r#""\x4""#, r#""\u{}""#, r#""\u{110000}""#] {
            let (_, diagnostics) = lex(src);
            assert_eq!(diagnostics.len(), 1, "for {src:?}");
        }
    }

    #[test]
    fn tokenizes_non_ascii_identifiers() {
        assert_eq!(kinds("café"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("变量"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("_é"), vec![TokenKind::Identifier]);
        assert_eq!(kinds("Straße"), vec![TokenKind::Identifier]);
    }

    #[test]
    fn trailing_dot_without_digit_is_not_a_float() {
        assert_eq!(kinds("1."), vec![TokenKind::IntLiteral, TokenKind::Period]);
    }

    #[test]
    fn digit_separators_only_apply_between_digits() {
        assert_eq!(kinds("1_000_000"), vec![TokenKind::IntLiteral]);
        assert_eq!(kinds("3.14_15"), vec![TokenKind::FloatLiteral]);
        assert_eq!(
            kinds("1_ _"),
            vec![
                TokenKind::IntLiteral,
                TokenKind::Wildcard,
                TokenKind::Wildcard
            ]
        );
    }

    #[test]
    fn tokenizes_suffixed_int_literals_as_one_token() {
        for src in [
            "42_i8",
            "42_i16",
            "42_i32",
            "42_i64",
            "42_u8",
            "42_u16",
            "42_u32",
            "42_u64",
            "1_000_000_i64",
        ] {
            let (tokens, diagnostics) = lex(src);
            assert!(diagnostics.is_empty(), "unexpected diagnostics for {src:?}");
            assert_eq!(
                tokens.iter().map(|t| t.kind).collect::<Vec<_>>(),
                vec![TokenKind::IntLiteral],
                "lexing {src:?}"
            );
            assert_eq!(
                tokens[0].span.as_tuple(),
                (0, src.chars().count()),
                "the suffix should be part of the literal's span for {src:?}"
            );
        }
    }

    #[test]
    fn tokenizes_suffixed_float_literals_as_one_token() {
        for src in ["3.14_f32", "3.14_f64"] {
            assert_eq!(kinds(src), vec![TokenKind::FloatLiteral], "lexing {src:?}");
        }
    }

    #[test]
    fn int_syntax_literal_with_a_float_suffix_is_still_an_int_literal_token() {
        assert_eq!(kinds("5_f64"), vec![TokenKind::IntLiteral]);
    }

    #[test]
    fn lexer_does_not_validate_suffix_names() {
        assert_eq!(kinds("42_bogus"), vec![TokenKind::IntLiteral]);
    }

    #[test]
    fn suffix_must_be_directly_adjacent_to_the_number() {
        assert_eq!(
            kinds("42 _i64"),
            vec![TokenKind::IntLiteral, TokenKind::Identifier]
        );
    }

    #[test]
    fn range_after_int_literal_is_not_lexed_as_float() {
        assert_eq!(
            kinds("5..10"),
            vec![
                TokenKind::IntLiteral,
                TokenKind::ExclRange,
                TokenKind::IntLiteral
            ]
        );
        assert_eq!(
            kinds("5..=10"),
            vec![
                TokenKind::IntLiteral,
                TokenKind::InclRange,
                TokenKind::IntLiteral
            ]
        );
    }

    #[test]
    fn tokenizes_multi_char_operators() {
        let pairs = [
            ("->", TokenKind::Arrow),
            ("=>", TokenKind::FatArrow),
            ("::", TokenKind::DoubleColon),
            ("==", TokenKind::DoubleEquals),
            ("!=", TokenKind::BangEquals),
            ("&&", TokenKind::DoubleAmp),
            ("||", TokenKind::DoublePipe),
            ("<=", TokenKind::LessEqual),
            (">=", TokenKind::GreaterEqual),
            ("+=", TokenKind::PlusEquals),
            ("-=", TokenKind::MinusEquals),
            ("*=", TokenKind::MulEquals),
            ("/=", TokenKind::DivEquals),
            ("%=", TokenKind::ModEquals),
            ("..", TokenKind::ExclRange),
            ("..=", TokenKind::InclRange),
        ];
        for (src, expected) in pairs {
            assert_eq!(kinds(src), vec![expected], "lexing {src:?}");
        }
    }

    #[test]
    fn double_plus_and_double_minus_are_not_single_tokens() {
        assert_eq!(
            kinds("a++b"),
            vec![
                TokenKind::Identifier,
                TokenKind::Plus,
                TokenKind::Plus,
                TokenKind::Identifier
            ]
        );
        assert_eq!(
            kinds("a--b"),
            vec![
                TokenKind::Identifier,
                TokenKind::Minus,
                TokenKind::Minus,
                TokenKind::Identifier
            ]
        );
    }

    #[test]
    fn tokenizes_single_char_operators_not_greedily_extended() {
        let pairs = [
            ("&", TokenKind::Amp),
            ("|", TokenKind::Pipe),
            ("<", TokenKind::OpenAngle),
            (">", TokenKind::CloseAngle),
            ("=", TokenKind::Equals),
            (":", TokenKind::Colon),
            (".", TokenKind::Period),
            ("+", TokenKind::Plus),
            ("-", TokenKind::Minus),
            ("!", TokenKind::Bang),
            ("?", TokenKind::Try),
        ];
        for (src, expected) in pairs {
            assert_eq!(kinds(src), vec![expected], "lexing {src:?}");
        }
    }

    #[test]
    fn minus_arrow_is_not_confused_with_decrement() {
        assert_eq!(kinds("->"), vec![TokenKind::Arrow]);
        assert_eq!(kinds("- >"), vec![TokenKind::Minus, TokenKind::CloseAngle]);
    }

    #[test]
    fn negative_numbers_lex_as_separate_minus_and_literal() {
        assert_eq!(kinds("-1"), vec![TokenKind::Minus, TokenKind::IntLiteral]);
    }

    #[test]
    fn tokenizes_string_with_escapes() {
        let (tokens, diagnostics) = lex(r#""hello\n\t\"world\"""#);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);
    }

    #[test]
    fn string_literal_can_span_multiple_lines() {
        let (tokens, diagnostics) = lex("\"line1\nline2\"");
        assert!(diagnostics.is_empty());
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].kind, TokenKind::StrLiteral);
    }

    #[test]
    fn tokenizes_char_literals() {
        assert_eq!(kinds("'a'"), vec![TokenKind::CharLiteral]);
        assert_eq!(kinds(r"'\n'"), vec![TokenKind::CharLiteral]);
        assert_eq!(kinds(r"'\''"), vec![TokenKind::CharLiteral]);
        assert_eq!(kinds(r"'\\'"), vec![TokenKind::CharLiteral]);
    }

    #[test]
    fn reports_char_literal_with_too_many_characters() {
        let (tokens, diagnostics) = lex("'ab'");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("too many characters"));
        assert_eq!(tokens[0].kind, TokenKind::CharLiteral);
    }

    #[test]
    fn reports_unterminated_char_literal_at_newline() {
        let (_, diagnostics) = lex("'\\0\nlet");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unterminated character"));
    }

    #[test]
    fn reports_unterminated_char_literal_at_semicolon() {
        let (_, diagnostics) = lex("'\\0;");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unterminated character"));
    }

    #[test]
    fn reports_unterminated_char_literal_at_eof() {
        let (_, diagnostics) = lex("'\\0");
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unterminated character"));
    }

    #[test]
    fn labels_are_distinct_from_char_literals() {
        assert_eq!(
            kinds("'outer: while true { break 'outer; }"),
            vec![
                TokenKind::Label,
                TokenKind::Colon,
                TokenKind::WhileKw,
                TokenKind::TrueKw,
                TokenKind::OpenBrace,
                TokenKind::BreakKw,
                TokenKind::Label,
                TokenKind::Semicolon,
                TokenKind::CloseBrace,
            ]
        );
    }

    #[test]
    fn line_comment_stops_at_newline() {
        let (tokens, diagnostics) = lex("1 // comment\n2");
        assert!(diagnostics.is_empty());
        assert_eq!(
            tokens.iter().map(|t| &t.kind).collect::<Vec<_>>(),
            vec![&TokenKind::IntLiteral, &TokenKind::IntLiteral]
        );
    }

    #[test]
    fn block_comment_is_skipped() {
        let (tokens, diagnostics) = lex("1 /* comment \n spanning lines */ 2");
        assert!(diagnostics.is_empty());
        assert_eq!(
            tokens.iter().map(|t| &t.kind).collect::<Vec<_>>(),
            vec![&TokenKind::IntLiteral, &TokenKind::IntLiteral]
        );
    }

    #[test]
    fn block_comments_nest() {
        let (tokens, diagnostics) = lex("/* outer /* inner */ 1 */");
        assert!(diagnostics.is_empty());
        assert!(tokens.is_empty());
    }

    #[test]
    fn nested_block_comment_missing_inner_close_is_unterminated() {
        let (_, diagnostics) = lex("/* outer /* inner */");
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .message
                .contains("unterminated block comment")
        );
    }

    #[test]
    fn deeply_nested_block_comments_are_skipped() {
        let (tokens, diagnostics) = lex("/* a /* b /* c */ d */ e */ 1");
        assert!(diagnostics.is_empty());
        assert_eq!(
            tokens.iter().map(|t| &t.kind).collect::<Vec<_>>(),
            vec![&TokenKind::IntLiteral]
        );
    }

    #[test]
    fn mixed_whitespace_is_skipped() {
        assert_eq!(
            kinds("1\t\n \r\n2"),
            vec![TokenKind::IntLiteral, TokenKind::IntLiteral]
        );
    }

    #[test]
    fn accumulates_multiple_diagnostics_across_a_file() {
        let (_, diagnostics) = lex("@ 1 # 2");
        assert_eq!(diagnostics.len(), 2);
        assert!(diagnostics[0].message.contains("'@'"));
        assert!(diagnostics[1].message.contains("'#'"));
    }

    #[test]
    fn token_spans_are_correct_char_offsets() {
        let (tokens, _) = lex("let x = 1;");
        assert_eq!(tokens[0].span.as_tuple(), (0, 3));
        assert_eq!(tokens[1].span.as_tuple(), (4, 5));
        assert_eq!(tokens[2].span.as_tuple(), (6, 7));
        assert_eq!(tokens[3].span.as_tuple(), (8, 9));
        assert_eq!(tokens[4].span.as_tuple(), (9, 10));
    }

    #[test]
    fn file_offset_shifts_all_spans() {
        crate::testing::clear_diagnostics();
        let chars: Vec<char> = "foo".chars().collect();
        let tokens = Lexer::new(crate::testing::session(), &chars, 100).tokenize();
        assert_eq!(tokens[0].span.as_tuple(), (100, 103));
    }

    #[test]
    fn tokenizes_function_declaration() {
        assert_eq!(
            kinds("fun add(x: i32, y: i32) -> i32 {\n    return x + y;\n}"),
            vec![
                TokenKind::FunKw,
                TokenKind::Identifier,
                TokenKind::OpenParen,
                TokenKind::Identifier,
                TokenKind::Colon,
                TokenKind::I32,
                TokenKind::Comma,
                TokenKind::Identifier,
                TokenKind::Colon,
                TokenKind::I32,
                TokenKind::CloseParen,
                TokenKind::Arrow,
                TokenKind::I32,
                TokenKind::OpenBrace,
                TokenKind::ReturnKw,
                TokenKind::Identifier,
                TokenKind::Plus,
                TokenKind::Identifier,
                TokenKind::Semicolon,
                TokenKind::CloseBrace,
            ]
        );
    }

    #[test]
    fn tokenizes_projecting_function_signature() {
        assert_eq!(
            kinds("fun min(x: any i32, y: any i32) -> any i32 {"),
            vec![
                TokenKind::FunKw,
                TokenKind::Identifier,
                TokenKind::OpenParen,
                TokenKind::Identifier,
                TokenKind::Colon,
                TokenKind::AnyKw,
                TokenKind::I32,
                TokenKind::Comma,
                TokenKind::Identifier,
                TokenKind::Colon,
                TokenKind::AnyKw,
                TokenKind::I32,
                TokenKind::CloseParen,
                TokenKind::Arrow,
                TokenKind::AnyKw,
                TokenKind::I32,
                TokenKind::OpenBrace,
            ]
        );
    }

    #[test]
    fn tokenizes_enum_with_match() {
        let src =
            "enum Shape {\n    Circle: f64;\n}\nmatch shape {\n    .Circle => 1,\n    _ => 0\n};";
        assert_eq!(
            kinds(src),
            vec![
                TokenKind::EnumKw,
                TokenKind::Identifier,
                TokenKind::OpenBrace,
                TokenKind::Identifier,
                TokenKind::Colon,
                TokenKind::F64,
                TokenKind::Semicolon,
                TokenKind::CloseBrace,
                TokenKind::MatchKw,
                TokenKind::Identifier,
                TokenKind::OpenBrace,
                TokenKind::Period,
                TokenKind::Identifier,
                TokenKind::FatArrow,
                TokenKind::IntLiteral,
                TokenKind::Comma,
                TokenKind::Wildcard,
                TokenKind::FatArrow,
                TokenKind::IntLiteral,
                TokenKind::CloseBrace,
                TokenKind::Semicolon,
            ]
        );
    }

    #[test]
    fn render_sample_report() {
        crate::testing::clear_diagnostics();
        let src = "let x = \"never closed\nlet y = '';\nlet z = @;\n";
        let chars: Vec<char> = src.chars().collect();
        let offset = crate::testing::add_file(
            "<test>".to_string(),
            chars.clone(),
            crate::driver::source::FileOrigin::User,
        );

        Lexer::new(crate::testing::session(), &chars, offset).tokenize();
        crate::testing::session().report();
    }
}
