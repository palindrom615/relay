/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 *
 * @generated SignedSource<<abf5650dd4123839bc937cd93d4dc06e>>
 */

mod generate_kotlin;

use fixture_tests::test_fixture;
use generate_kotlin::transform_fixture;

#[tokio::test]
async fn catch_and_spread() {
    let input = include_str!("generate_kotlin/fixtures/catch-and-spread.graphql");
    let expected = include_str!("generate_kotlin/fixtures/catch-and-spread.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "catch-and-spread.graphql",
        "generate_kotlin/fixtures/catch-and-spread.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn catch_to_null_nested() {
    let input = include_str!("generate_kotlin/fixtures/catch-to-null-nested.graphql");
    let expected = include_str!("generate_kotlin/fixtures/catch-to-null-nested.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "catch-to-null-nested.graphql",
        "generate_kotlin/fixtures/catch-to-null-nested.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn catch_to_result_nested() {
    let input = include_str!("generate_kotlin/fixtures/catch-to-result-nested.graphql");
    let expected = include_str!("generate_kotlin/fixtures/catch-to-result-nested.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "catch-to-result-nested.graphql",
        "generate_kotlin/fixtures/catch-to-result-nested.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn custom_scalar_type_import() {
    let input = include_str!("generate_kotlin/fixtures/custom-scalar-type-import.graphql");
    let expected = include_str!("generate_kotlin/fixtures/custom-scalar-type-import.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "custom-scalar-type-import.graphql",
        "generate_kotlin/fixtures/custom-scalar-type-import.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn default_input() {
    let input = include_str!("generate_kotlin/fixtures/default-input.graphql");
    let expected = include_str!("generate_kotlin/fixtures/default-input.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "default-input.graphql",
        "generate_kotlin/fixtures/default-input.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn fragment_spread() {
    let input = include_str!("generate_kotlin/fixtures/fragment-spread.graphql");
    let expected = include_str!("generate_kotlin/fixtures/fragment-spread.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "fragment-spread.graphql",
        "generate_kotlin/fixtures/fragment-spread.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn inline_fragment() {
    let input = include_str!("generate_kotlin/fixtures/inline-fragment.graphql");
    let expected = include_str!("generate_kotlin/fixtures/inline-fragment.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "inline-fragment.graphql",
        "generate_kotlin/fixtures/inline-fragment.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn mutation_input_has_array() {
    let input = include_str!("generate_kotlin/fixtures/mutation-input-has-array.graphql");
    let expected = include_str!("generate_kotlin/fixtures/mutation-input-has-array.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "mutation-input-has-array.graphql",
        "generate_kotlin/fixtures/mutation-input-has-array.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn mutation_with_enums_on_fragment() {
    let input = include_str!("generate_kotlin/fixtures/mutation-with-enums-on-fragment.graphql");
    let expected =
        include_str!("generate_kotlin/fixtures/mutation-with-enums-on-fragment.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "mutation-with-enums-on-fragment.graphql",
        "generate_kotlin/fixtures/mutation-with-enums-on-fragment.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn relay_resolver_output_type() {
    let input = include_str!("generate_kotlin/fixtures/relay-resolver-output-type.graphql");
    let expected = include_str!("generate_kotlin/fixtures/relay-resolver-output-type.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "relay-resolver-output-type.graphql",
        "generate_kotlin/fixtures/relay-resolver-output-type.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn required() {
    let input = include_str!("generate_kotlin/fixtures/required.graphql");
    let expected = include_str!("generate_kotlin/fixtures/required.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "required.graphql",
        "generate_kotlin/fixtures/required.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn simple() {
    let input = include_str!("generate_kotlin/fixtures/simple.graphql");
    let expected = include_str!("generate_kotlin/fixtures/simple.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "simple.graphql",
        "generate_kotlin/fixtures/simple.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn sealed_parse() {
    let input = include_str!("generate_kotlin/fixtures/sealed-parse.graphql");
    let expected = include_str!("generate_kotlin/fixtures/sealed-parse.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "sealed-parse.graphql",
        "generate_kotlin/fixtures/sealed-parse.expected",
        input,
        expected,
    )
    .await;
}

#[tokio::test]
async fn variables_conversion() {
    let input = include_str!("generate_kotlin/fixtures/variables-conversion.graphql");
    let expected = include_str!("generate_kotlin/fixtures/variables-conversion.expected");
    test_fixture(
        transform_fixture,
        file!(),
        "variables-conversion.graphql",
        "generate_kotlin/fixtures/variables-conversion.expected",
        input,
        expected,
    )
    .await;
}
