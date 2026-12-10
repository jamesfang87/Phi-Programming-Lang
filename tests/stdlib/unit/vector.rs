use super::*;

#[test]
fn for_loop_consumes_an_owned_vector() {
    run(
        "vector_for_owned",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    let mut total = 0;
    for value in values {
        total += value;
    }
    println(total);
}
"#,
        "3\n",
    );
}

#[test]
fn for_loop_over_a_mutable_vector_writes_through_each_element() {
    run(
        "vector_for_mut",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    for value in &mut values {
        *value += 10;
    }
    println(values[0]);
    println(values[1]);
}
"#,
        "11\n12\n",
    );
}

#[test]
fn mutable_indexing_borrows_and_writes_through_an_element() {
    run(
        "vector_mut_index",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    let first = &mut values[0];
    *first = 10;
    values[1] += 5;
    println(values[0]);
    println(values[1]);
}
"#,
        "10\n7\n",
    );
}

#[test]
fn mutable_method_call_through_an_indexed_element() {
    run(
        "vector_mut_index_method",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut outer: Vector<Vector<i32>> = Vector::empty();
    outer.push(Vector::empty());
    outer[0].push(9);
    println(outer[0].len());
    println(*outer[0][0]);
}
"#,
        "1\n9\n",
    );
}

#[test]
fn mutable_array_indexing_works_the_same_way() {
    run(
        "array_mut_index",
        r#"module app;
fun main() {
    let mut values = new [0; 3];
    (*values)[0] = 1;
    let first = &mut (*values)[0];
    *first = 7;
    (*values)[1] += 2;
    println((*values)[0]);
    println((*values)[1]);
}
"#,
        "7\n2\n",
    );
}

#[test]
fn an_empty_vector_has_zero_length() {
    run(
        "vector_empty",
        r#"module app;
import std::vector::Vector;
fun main() {
    let values: Vector<i32> = Vector::empty();
    println(values.len());
    println(values.is_empty());
}
"#,
        "0\ntrue\n",
    );
}

#[test]
fn push_and_pop_behave_like_a_stack() {
    run(
        "vector_push_pop",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    println(values.len());
    println(values.pop().unwrap());
    println(values.pop().unwrap());
    let empty = values.pop();
    println(empty.is_none());
    println(values.is_empty());
}
"#,
        "2\n2\n1\ntrue\ntrue\n",
    );
}

#[test]
fn get_and_index_project_an_element() {
    run(
        "vector_get",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(4);
    values.push(5);
    println(*values.get(1).unwrap());
    let missing = values.get(2);
    println(missing.is_none());
    println(values[0]);
}
"#,
        "5\ntrue\n4\n",
    );
}

#[test]
fn index_set_replaces_an_element() {
    run(
        "vector_index_set",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    values[0] = 9;
    println(values[0]);
    println(values[1]);
}
"#,
        "9\n2\n",
    );
}

#[test]
fn clear_leaves_an_empty_vector() {
    run(
        "vector_clear",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    values.clear();
    println(values.len());
    println(values.is_empty());
}
"#,
        "0\ntrue\n",
    );
}

#[test]
fn growth_keeps_every_element_in_order() {
    run(
        "vector_grow",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    let mut i = 0;
    while i < 100 {
        values.push(i);
        i += 1;
    }
    println(values.len());
    println(values[0]);
    println(values[99]);
}
"#,
        "100\n0\n99\n",
    );
}

#[test]
fn insert_and_remove_shift_the_tail() {
    run(
        "vector_insert_remove",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(3);
    values.insert(1, 2);
    println(values.len());
    println(values[0]);
    println(values[1]);
    println(values[2]);
    let middle = values.remove(1);
    println(middle);
    println(values[0]);
    println(values[1]);
}
"#,
        "3\n1\n2\n3\n2\n1\n3\n",
    );
}

#[test]
fn truncate_drops_the_tail() {
    run(
        "vector_truncate",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    values.push(3);
    values.truncate(1);
    println(values.len());
    println(values[0]);
}
"#,
        "1\n1\n",
    );
}

#[test]
fn resize_grows_and_shrinks() {
    run(
        "vector_resize",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.resize(3, 7);
    println(values.len());
    println(values[2]);
    values.resize(1, 9);
    println(values.len());
    println(values[0]);
}
"#,
        "3\n7\n1\n7\n",
    );
}

#[test]
fn retain_keeps_only_matching_elements() {
    run(
        "vector_retain",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    values.push(3);
    values.push(4);
    values.retain(|value| *value % 2 == 0);
    println(values.len());
    println(values[0]);
    println(values[1]);
}
"#,
        "2\n2\n4\n",
    );
}

#[test]
fn drain_yields_removed_elements() {
    run(
        "vector_drain",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    let mut drained = values.drain();
    println(drained.next().unwrap());
    println(drained.next().unwrap());
    let exhausted = drained.next();
    println(exhausted.is_none());
    println(values.is_empty());
}
"#,
        "1\n2\ntrue\ntrue\n",
    );
}

#[test]
fn iter_mut_writes_through_each_element() {
    run(
        "vector_iter_mut",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(1);
    values.push(2);
    let mut iter = values.iter_mut();
    while true {
        let item = iter.next();
        if item.is_none() { break; }
        let entry = item.unwrap();
        *entry = *entry + 10;
    }
    println(values[0]);
    println(values[1]);
}
"#,
        "11\n12\n",
    );
}

#[test]
fn a_vector_iterator_yields_each_element_and_then_none() {
    run(
        "vector_iter",
        r#"module app;
import std::vector::Vector;
fun main() {
    let mut values: Vector<i32> = Vector::empty();
    values.push(6);
    values.push(7);
    let borrowed = &values;
    let mut iter = borrowed.into_iter();
    println(*iter.next().unwrap());
    println(*iter.next().unwrap());
    let exhausted = iter.next();
    println(exhausted.is_none());
}
"#,
        "6\n7\ntrue\n",
    );
}
