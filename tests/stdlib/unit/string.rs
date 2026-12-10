use super::*;

#[test]
fn empty_and_from_build_the_expected_contents() {
    run(
        "string_construct",
        r#"module app;
import std::string::String;
fun main() {
    let empty = String::empty();
    println(empty.len());
    println(empty.is_empty());
    let text = String::from("abc");
    println(text.len());
    println(text.is_empty());
    println(text.as_str());
}
"#,
        "0\ntrue\n3\nfalse\nabc\n",
    );
}

#[test]
fn as_bytes_exposes_the_backing_bytes() {
    run(
        "string_as_bytes",
        r#"module app;
import std::string::String;
fun main() {
    let text = String::from("abc");
    let bytes = text.as_bytes();
    println(bytes.len());
    println(bytes[0]);
    println(bytes[2]);
}
"#,
        "3\n97\n99\n",
    );
}

#[test]
fn push_str_and_push_char_append_text() {
    run(
        "string_push_text",
        r#"module app;
import std::string::String;
fun main() {
    let mut text = String::from("ab");
    text.push_str("cd");
    text.push_char('!');
    println(text.as_str());
    println(text.len());
}
"#,
        "abcd!\n5\n",
    );
}

#[test]
fn push_integer_and_float_helpers_append_number_text() {
    run(
        "string_push_numbers",
        r#"module app;
import std::string::String;
fun main() {
    let mut text = String::empty();
    text.push_u64(42_u64);
    text.push_char(',');
    text.push_i64(-7_i64);
    text.push_char(',');
    text.push_i64(0_i64);
    println(text.as_str());
}
"#,
        "42,-7,0\n",
    );
}

#[test]
fn push_f32_and_push_f64_append_float_text() {
    run(
        "string_push_float",
        r#"module app;
import std::string::String;
fun main() {
    let mut text = String::empty();
    text.push_f32(1.5_f32);
    text.push_char(',');
    text.push_f64(2.25_f64);
    println(text.as_str());
}
"#,
        "1.5,2.25\n",
    );
}

#[test]
fn clear_empties_the_contents() {
    run(
        "string_clear",
        r#"module app;
import std::string::String;
fun main() {
    let mut text = String::from("abc");
    text.clear();
    println(text.len());
    println(text.is_empty());
    println(text.as_str());
}
"#,
        "0\ntrue\n\n",
    );
}

#[test]
fn bytes_contains_prefixes_and_suffixes() {
    run(
        "string_search",
        r#"module app;
import std::string::String;
fun main() {
    let text = String::from("hello world");
    println(text.bytes().len());
    println(text.contains("lo wo"));
    println(text.contains("missing"));
    println(text.starts_with("hello"));
    println(text.ends_with("world"));
    println("abc".contains("b"));
}
"#,
        "11\ntrue\nfalse\ntrue\ntrue\ntrue\n",
    );
}

#[test]
fn split_yields_owned_pieces() {
    run(
        "string_split",
        r#"module app;
import std::string::String;
fun main() {
    let text = String::from("a,b,c");
    let mut parts = text.split(",");
    println(parts.next().unwrap());
    println(parts.next().unwrap());
    println(parts.next().unwrap());
    let exhausted = parts.next();
    println(exhausted.is_none());
}
"#,
        "a\nb\nc\ntrue\n",
    );
}

#[test]
fn chars_decodes_utf8() {
    run(
        "string_chars",
        r#"module app;
import std::string::String;
fun main() {
    let text = String::from("a😀");
    let mut chars = text.chars();
    let first = chars.next().unwrap();
    let second = chars.next().unwrap();
    let exhausted = chars.next();
    println(first as u32);
    println(second as u32);
    println(exhausted.is_none());
}
"#,
        "97\n128512\ntrue\n",
    );
}

#[test]
fn slice_copies_a_byte_range() {
    run(
        "string_slice",
        r#"module app;
import std::string::String;
fun main() {
    let text = String::from("abcdef");
    let part = text.slice(1, 4);
    println(part.as_str());
    println("xyz".slice(1, 3));
    println(text[0]);
}
"#,
        "bcd\nyz\n97\n",
    );
}

#[test]
fn parse_reads_numbers() {
    run(
        "string_parse",
        r#"module app;
import std::string::String;
fun main() {
    println("42".parse().unwrap());
    println("-7".parse_i64().unwrap());
    println("12".parse_u64().unwrap());
    println("1.5".parse_f64().unwrap());
    let missing = "nope".parse_i64();
    println(missing.is_none());
    let nine = String::from("9");
    println(nine.parse_i64().unwrap());
}
"#,
        "42\n-7\n12\n1.5\ntrue\n9\n",
    );
}

#[test]
fn equality_and_ordering_compare_the_contents() {
    run(
        "string_compare",
        r#"module app;
import std::string::String;
fun main() {
    let a = String::from("abc");
    let b = String::from("abc");
    let c = String::from("abd");
    println(a == b);
    println(a == c);
    println(a < c);
    println(c < a);
}
"#,
        "true\nfalse\ntrue\nfalse\n",
    );
}

#[test]
fn add_concatenates_every_string_and_str_combination() {
    run(
        "string_add",
        r#"module app;
import std::string::String;
fun main() {
    let a = String::from("ab");
    let b = String::from("cd");
    let first = a + b;
    println(first.as_str());
    let second = a + "!";
    println(second.as_str());
    let third = "pre:" + b;
    println(third.as_str());
}
"#,
        "abcd\nab!\npre:cd\n",
    );
}
