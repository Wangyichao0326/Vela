use std::collections::{BTreeMap, BTreeSet};

use fluent_syntax::ast::{Entry, Expression, InlineExpression, PatternElement};

use super::*;

fn signatures<'a>(
    bundle: &'static Bundle,
    file: &'a str,
    seen: &mut BTreeSet<&'a str>,
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let Ok(resource) = fluent_syntax::parser::parse(file) else {
        unreachable!("invalid Fluent resource");
    };
    let mut messages = BTreeMap::new();
    for entry in resource.body {
        let Entry::Message(message) = entry else {
            continue;
        };
        let id = message.id.name;
        assert!(seen.insert(id), "duplicate ID {id}");
        let Some(pattern) = message.value else {
            unreachable!("message {id} has no value");
        };
        let parameters: BTreeSet<_> = pattern
            .elements
            .iter()
            .filter_map(|element| match element {
                PatternElement::Placeable {
                    expression: Expression::Inline(InlineExpression::VariableReference { id }),
                } => Some(id.name),
                _ => None,
            })
            .collect();
        let mut args = FluentArgs::new();
        for name in &parameters {
            args.set(*name, "example");
        }
        assert!(render(bundle, id, &args).is_some(), "invalid message {id}");
        messages.insert(id, parameters);
    }
    messages
}

#[test]
fn english_and_chinese_have_matching_ids_and_parameters_in_each_file() {
    let mut english_ids = BTreeSet::new();
    let mut chinese_ids = BTreeSet::new();
    for (english, chinese) in EN_RESOURCES.into_iter().zip(ZH_RESOURCES) {
        assert_eq!(
            signatures(&EN, english, &mut english_ids),
            signatures(&ZH, chinese, &mut chinese_ids),
        );
    }
}

#[test]
fn dynamic_values_are_literal_in_both_languages() {
    let value = "C:/项目/{ $provider }";
    let msg = UiText::with_args(
        "model-switched",
        [("provider", "example"), ("model", value)],
    );
    assert_eq!(
        msg.display(UiLanguage::English),
        format!("Model switched: example · {value}")
    );
    assert_eq!(
        msg.display(UiLanguage::Chinese),
        format!("已切换模型：example · {value}")
    );
}
