use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::graph::{Binding, InputValues, Kind, Node, Output, Value, ValueType};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Gate {
    pub condition: String,
    pub outcome: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ConditionOperator {
    IsTrue,
    IsFalse,
    AllTrue,
    AnyTrue,
    TextEquals,
    TextContains,
    IntegerEquals,
    IntegerGreaterThan,
    IntegerLessThan,
}

impl ConditionOperator {
    pub fn inputs(self) -> Vec<(&'static str, ValueType)> {
        let kind = match self {
            Self::IsTrue | Self::IsFalse => return vec![("left", ValueType::Boolean)],
            Self::AllTrue | Self::AnyTrue => ValueType::Boolean,
            Self::TextEquals | Self::TextContains => ValueType::Text,
            Self::IntegerEquals | Self::IntegerGreaterThan | Self::IntegerLessThan => {
                ValueType::Integer
            }
        };
        vec![("left", kind), ("right", kind)]
    }

    fn evaluate(self, left: Value, right: Option<Value>) -> Result<bool, &'static str> {
        match (self, left, right) {
            (Self::IsTrue, Value::Boolean(left), None) => Ok(left),
            (Self::IsFalse, Value::Boolean(left), None) => Ok(!left),
            (Self::AllTrue, Value::Boolean(left), Some(Value::Boolean(right))) => Ok(left && right),
            (Self::AnyTrue, Value::Boolean(left), Some(Value::Boolean(right))) => Ok(left || right),
            (Self::TextEquals, Value::Text(left), Some(Value::Text(right))) => Ok(left == right),
            (Self::TextContains, Value::Text(left), Some(Value::Text(right))) => {
                Ok(left.contains(&right))
            }
            (Self::IntegerEquals, Value::Integer(left), Some(Value::Integer(right))) => {
                Ok(left == right)
            }
            (Self::IntegerGreaterThan, Value::Integer(left), Some(Value::Integer(right))) => {
                Ok(left > right)
            }
            (Self::IntegerLessThan, Value::Integer(left), Some(Value::Integer(right))) => {
                Ok(left < right)
            }
            _ => Err("Invalid condition inputs."),
        }
    }
}

pub(super) fn selectable(kind: ValueType) -> bool {
    kind.file()
        || matches!(
            kind,
            ValueType::Text | ValueType::Boolean | ValueType::Metadata | ValueType::Archive
        )
}

pub(super) fn require_condition(
    id: &str,
    nodes: &BTreeMap<&str, &Node>,
) -> Result<(), &'static str> {
    if nodes
        .get(id)
        .is_some_and(|node| node.kind == Kind::Condition)
    {
        Ok(())
    } else {
        Err("Choose a Condition step.")
    }
}

type Path<'a> = BTreeMap<&'a str, bool>;

fn require<'a>(path: &mut Path<'a>, condition: &'a str, outcome: bool) -> Result<(), &'static str> {
    if path
        .insert(condition, outcome)
        .is_some_and(|previous| previous != outcome)
    {
        Err("This step combines incompatible branches. Use a Select step to join them.")
    } else {
        Ok(())
    }
}

pub(super) fn validate_paths<'a>(
    plan: &[&'a Node],
    dependencies: &BTreeMap<&str, BTreeSet<&'a str>>,
    outputs: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut paths: BTreeMap<&str, Path<'a>> = BTreeMap::new();
    for node in plan {
        let result = (|| {
            let mut path = Path::new();
            let condition = node
                .select_condition()
                .filter(|_| node.kind == Kind::Select);
            let mut inherit = |source: &str| {
                for (&condition, &outcome) in &paths[source] {
                    require(&mut path, condition, outcome)?;
                }
                Ok::<(), &'static str>(())
            };
            if let Some(condition) = condition {
                inherit(condition)?;
            } else {
                for source in &dependencies[node.id.as_str()] {
                    inherit(source)?;
                }
            }
            if let Some(gate) = &node.when {
                if condition.is_some() {
                    inherit(&gate.condition)?;
                }
                require(&mut path, &gate.condition, gate.outcome)?;
            }

            if let Some(condition) = condition {
                for (slot, outcome) in [("on_true", true), ("on_false", false)] {
                    let mut available = path.clone();
                    require(&mut available, condition, outcome)?;
                    for source in node.settings[slot].step_sources() {
                        if !paths[source]
                            .iter()
                            .all(|(id, expected)| available.get(id) == Some(expected))
                        {
                            return Err(if outcome {
                                "The true input may be unavailable. Join any nested branches first."
                            } else {
                                "The false input may be unavailable. Join any nested branches first."
                            });
                        }
                    }
                }
            }
            Ok(path)
        })();
        paths.insert(
            &node.id,
            result.map_err(|error| format!("{}: {error}", node.title))?,
        );
    }
    for (name, source) in outputs {
        if !paths[source.as_str()].is_empty() {
            return Err(format!(
                "Output {name} can be skipped. Use a Select step for both outcomes."
            ));
        }
    }
    Ok(())
}

pub(super) enum Action {
    Skip,
    Save(Output),
    Dispatch,
}

pub(super) fn action(
    node: &Node,
    inputs: &InputValues,
    outputs: &BTreeMap<String, Output>,
    skipped: &BTreeSet<String>,
) -> Result<Action, &'static str> {
    let decision = |id: &str| match outputs.get(id) {
        Some(Output::Boolean { value }) => Ok(*value),
        _ => Err("Condition result is unavailable."),
    };
    let inactive = |id: &str| skipped.contains(id);
    if let Some(gate) = &node.when {
        if inactive(&gate.condition) || decision(&gate.condition)? != gate.outcome {
            return Ok(Action::Skip);
        }
    }
    if node.kind == Kind::Select {
        let condition = node
            .select_condition()
            .ok_or("Select condition is unavailable.")?;
        if inactive(condition) {
            return Ok(Action::Skip);
        }
        let slot = if decision(condition)? {
            "on_true"
        } else {
            "on_false"
        };
        if let Some(Binding::Step { step }) = node.settings.get(slot) {
            return outputs
                .get(step)
                .cloned()
                .map(Action::Save)
                .ok_or("Selected result is unavailable.");
        }
        return match node.resolve(slot, inputs, outputs)? {
            Some(Value::Text(text)) => Ok(Action::Save(Output::Text { text })),
            Some(Value::Boolean(value)) => Ok(Action::Save(Output::Boolean { value })),
            _ => Err("Selected value is unavailable."),
        };
    }
    if node.dependencies().iter().any(|id| inactive(id)) {
        return Ok(Action::Skip);
    }
    if let Some(operator) = node.condition {
        let left = node
            .resolve("left", inputs, outputs)?
            .ok_or("Condition input is unavailable.")?;
        let right = node.resolve("right", inputs, outputs)?;
        return Ok(Action::Save(Output::Boolean {
            value: operator.evaluate(left, right)?,
        }));
    }
    Ok(Action::Dispatch)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::gateway_demo::workflows::graph::Graph;

    fn flow() -> Graph {
        serde_json::from_value(json!({
            "schema":1,"title":"Route an image","max_usd_nanos":10,
            "inputs":{"premium":{"title":"Premium","kind":"boolean","default":false}},
            "nodes":[
                {"id":"result","title":"Result","kind":"select","model":"","max_usd_nanos":0,"select_type":"image",
                    "settings":{"condition":{"source":"step","step":"route"},"on_true":{"source":"step","step":"premium"},
                        "on_false":{"source":"step","step":"standard"}}},
                {"id":"premium","title":"Premium image","kind":"image","model":"example","max_usd_nanos":5,
                    "when":{"condition":"route","outcome":true},"settings":{"prompt":{"source":"fixed","value":"Premium"},
                        "aspect_ratio":{"source":"fixed","value":"1:1"}}},
                {"id":"standard","title":"Standard image","kind":"image","model":"example","max_usd_nanos":5,
                    "when":{"condition":"route","outcome":false},"settings":{"prompt":{"source":"fixed","value":"Standard"},
                        "aspect_ratio":{"source":"fixed","value":"1:1"}}},
                {"id":"route","title":"Choose quality","kind":"condition","model":"","max_usd_nanos":0,
                    "condition":"is_true","settings":{"left":{"source":"request","field":"premium"}}}
            ],
            "outputs":{"image":"result"}
        })).unwrap()
    }

    #[test]
    fn only_the_selected_branch_dispatches_and_the_join_keeps_the_artifact() {
        let graph = flow();
        let mut inputs = graph.resolve_inputs(BTreeMap::new()).unwrap();
        assert_eq!(inputs["premium"], Value::Boolean(false));
        assert!(graph
            .resolve_inputs(BTreeMap::from([("premium".into(), Value::Integer(1))]))
            .is_err());
        let plan = graph.compile().unwrap();
        assert_eq!(
            plan.nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ["route", "premium", "standard", "result"]
        );
        for outcome in [false, true] {
            inputs.insert("premium".into(), Value::Boolean(outcome));
            let mut outputs = BTreeMap::new();
            let mut skipped = BTreeSet::new();
            let mut dispatched = Vec::new();
            let request_id = ids::GatewayRequestId::generate();
            for node in &plan.nodes {
                match action(node, &inputs, &outputs, &skipped).unwrap() {
                    Action::Skip => {
                        skipped.insert(node.id.clone());
                    }
                    Action::Save(output) => {
                        outputs.insert(node.id.clone(), output);
                    }
                    Action::Dispatch => {
                        dispatched.push(node.id.as_str());
                        outputs.insert(
                            node.id.clone(),
                            Output::Image {
                                request_id: request_id.clone(),
                            },
                        );
                    }
                }
                // The worker restores these values between claims.
                outputs = serde_json::from_slice(&serde_json::to_vec(&outputs).unwrap()).unwrap();
                skipped = serde_json::from_slice(&serde_json::to_vec(&skipped).unwrap()).unwrap();
            }
            assert_eq!(dispatched, [if outcome { "premium" } else { "standard" }]);
            assert!(
                matches!(&outputs["result"], Output::Image { request_id: actual } if actual == &request_id)
            );
        }
    }

    #[test]
    fn validation_rejects_unavailable_connections_and_cycles() {
        let mut graph = flow();
        graph.outputs.insert("branch".into(), "premium".into());
        assert!(graph.compile().err().unwrap().contains("can be skipped"));

        let mut graph = flow();
        graph.nodes[1].settings.insert(
            "source_image".into(),
            Binding::Step {
                step: "standard".into(),
            },
        );
        assert!(graph
            .compile()
            .err()
            .unwrap()
            .contains("incompatible branches"));

        let mut graph = flow();
        graph.nodes[0].settings.insert(
            "on_true".into(),
            Binding::Step {
                step: "standard".into(),
            },
        );
        graph.nodes[0].settings.insert(
            "on_false".into(),
            Binding::Step {
                step: "premium".into(),
            },
        );
        assert!(graph
            .compile()
            .err()
            .unwrap()
            .contains("true input may be unavailable"));

        let mut graph = flow();
        graph.nodes[1].settings.insert(
            "source_image".into(),
            Binding::Step {
                step: "result".into(),
            },
        );
        assert!(graph.compile().err().unwrap().contains("circular"));
    }

    #[test]
    fn nested_select_joins_its_own_branches_and_preserves_the_outer_gate() {
        let mut graph = flow();
        let mut inner = graph.nodes[3].clone();
        inner.id = "inner".into();
        inner.when = Some(Gate {
            condition: "route".into(),
            outcome: true,
        });
        graph.nodes[1].when = Some(Gate {
            condition: "inner".into(),
            outcome: true,
        });
        let mut alternate = graph.nodes[1].clone();
        alternate.id = "alternate".into();
        alternate.when = Some(Gate {
            condition: "inner".into(),
            outcome: false,
        });
        let mut inner_select = graph.nodes[0].clone();
        inner_select.id = "inner_select".into();
        inner_select.settings.insert(
            "condition".into(),
            Binding::Step {
                step: "inner".into(),
            },
        );
        inner_select.settings.insert(
            "on_false".into(),
            Binding::Step {
                step: "alternate".into(),
            },
        );
        graph.nodes[0].settings.insert(
            "on_true".into(),
            Binding::Step {
                step: "inner_select".into(),
            },
        );
        graph.nodes.extend([inner, alternate, inner_select]);
        graph.max_usd_nanos += 5;
        assert!(graph.compile().is_ok());

        let outputs = BTreeMap::from([("route".into(), Output::Boolean { value: false })]);
        let inputs = graph.resolve_inputs(BTreeMap::new()).unwrap();
        assert!(matches!(
            action(&graph.nodes[4], &inputs, &outputs, &BTreeSet::new()),
            Ok(Action::Skip)
        ));
        let skipped = BTreeSet::from(["inner".into()]);
        assert!(matches!(
            action(&graph.nodes[6], &inputs, &outputs, &skipped),
            Ok(Action::Skip)
        ));
    }

    #[test]
    fn downstream_steps_inherit_a_gate_and_text_select_accepts_a_fixed_fallback() {
        let graph: Graph = serde_json::from_value(json!({
            "schema":1,"title":"Optional copy","max_usd_nanos":10,
            "inputs":{"enhance":{"title":"Enhance","kind":"boolean"}},
            "nodes":[
                {"id":"route","title":"Choose","kind":"condition","model":"","max_usd_nanos":0,"condition":"is_true",
                    "settings":{"left":{"source":"request","field":"enhance"}}},
                {"id":"write","title":"Write","kind":"text","model":"example","max_usd_nanos":5,
                    "when":{"condition":"route","outcome":true},"settings":{"prompt":{"source":"fixed","value":"Create a caption"},
                        "max_output_tokens":{"source":"fixed","value":64}}},
                {"id":"polish","title":"Polish","kind":"text","model":"example","max_usd_nanos":5,
                    "settings":{"prompt":{"source":"template","text":"Improve {{step.write}}"},
                        "max_output_tokens":{"source":"fixed","value":64}}},
                {"id":"result","title":"Result","kind":"select","model":"","max_usd_nanos":0,"select_type":"text",
                    "settings":{"condition":{"source":"step","step":"route"},"on_true":{"source":"step","step":"polish"},
                        "on_false":{"source":"fixed","value":"Basic caption"}}}
            ],
            "outputs":{"caption":"result"}
        })).unwrap();
        assert!(graph.compile().is_ok());
        let inputs = BTreeMap::from([("enhance".into(), Value::Boolean(false))]);
        let outputs = BTreeMap::from([("route".into(), Output::Boolean { value: false })]);
        let skipped = BTreeSet::from(["write".into()]);
        assert!(matches!(
            action(&graph.nodes[2], &inputs, &outputs, &skipped),
            Ok(Action::Skip)
        ));
        assert!(
            matches!(action(&graph.nodes[3], &inputs, &outputs, &skipped),
            Ok(Action::Save(Output::Text { text })) if text == "Basic caption")
        );
    }
}
