//! macOS forms expand to ordinary guarded input steps.

use super::*;
use crate::control::ActionBlockStep;

const MAX_FORM_STAGES: usize = 6;

pub(super) fn tools(batch: &Value, target: &Value) -> [Value; 3] {
    let envelope = &batch["envelope"];
    let observation_output = &batch["output"];
    let returns = &batch["return_observation"];
    let positive = json!({"type":"integer","minimum":1});
    let form = json!({
        "name":"desktop_form",
        "description":"Open, fill, and optionally save a form in one guarded call using exact control labels, on macOS direct routing with action blocks enabled. Use open alone with return_observation:true to inspect an unfamiliar form. For known fields, group opening, filling, and saving in one call. Example fields: [{\"text\":{\"label\":\"Name\",\"value\":\"Alex\"}},{\"select\":{\"label\":\"Country\",\"option\":\"Canada\"}}]. Text inserts at the focused field, so use it for empty fields or an intentional insertion. Omit save to inspect first. Stops before unverified dependent steps or local review; never replay the applied prefix.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "open":{"description":"Optional opener: an exact control label or a label and visible row anchor such as {\"label\":\"Edit\",\"within\":\"Order 42\"}.",
                 "anyOf":[{"type":"string","minLength":1},target]},
            "scroll_to":{"type":"string","enum":["top","bottom"],
                "description":"Jump the focused scroll area to this edge before the stage's opener or fields, using the normal Home or End key."},
            "fields":{"type":"array","maxItems":ActionBlock::MAX_STEPS,
                "description":"Ordered form inputs using exact labels. Text inserts at the focused field; use it for an empty field or intentional insertion.","items":{
                "type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
                "properties":{
                    "text":{"type":"object","additionalProperties":false,"required":["label","value"],
                        "properties":{"label":{"type":"string","minLength":1},"value":{"type":"string","minLength":1}}},
                    "select":{"type":"object","additionalProperties":false,"required":["label","option"],
                        "properties":{"label":{"type":"string","minLength":1},"option":{"type":"string","minLength":1}}},
                     "click":{"type":"object","additionalProperties":false,"required":["label"],
                         "properties":{"label":{"type":"string","minLength":1}}},
                     "scroll_to":{"type":"string","enum":["top","bottom"],
                         "description":"Jump to an edge of the focused scroll area before the next operation or save."},
                    "scroll":{"type":"object","additionalProperties":false,"required":["direction","lines"],
                        "properties":{"direction":{"type":"string","enum":["up","down"]},
                            "lines":{"type":"integer","minimum":1,"maximum":20,
                                "description":"Wheel lines; not pixels. Use before save when it is below or above the viewport."}}}
                }
            }},
            "save":{"type":"string","minLength":1,"description":"Optional exact label of the save or apply button."},
            "save_expect_text":{"type":"string","minLength":1,"maxLength":160,
                "description":"Optional exact visible confirmation line expected to appear after save. Use only when you know the wording. The step stops without clicking if the line is already visible."},
            "envelope":envelope,"return_observation":returns,"output":observation_output,
            "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
            "monitor_id":{"type":"string","minLength":1}
        }}
    });
    let opener = &form["inputSchema"]["properties"]["open"];
    let inspection_opener = json!({"anyOf":[{"type":"string","minLength":1},{
        "type":"object","additionalProperties":false,"required":["label"],
        "properties":{"label":{"type":"string","minLength":1},
            "within":{"type":"string","minLength":1,"description":"Exact visible text in the same table row."}}
    }]});
    let inspection = json!({
        "name":"desktop_inspect_views",
        "description":"Click known tab or form openers in the current macOS window, returning one real JPEG after each click. Use this to inspect several views before planning a multi-form task. Supply exact labels in order, including any navigation needed between views. Observe the starting window first. Stop on unverified progress, review, or focus loss. Earlier screenshots are for planning; only the last is current.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["views"],"properties":{
            "views":{"type":"array","minItems":1,"maxItems":MAX_FORM_STAGES,"items":inspection_opener},
            "envelope":envelope,
            "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
            "monitor_id":{"type":"string","minLength":1}
        }}
    });
    let stage = json!({"type":"object","additionalProperties":false,"properties":{
        "open":opener,
        "scroll_to":form["inputSchema"]["properties"]["scroll_to"],
        "fields":form["inputSchema"]["properties"]["fields"],
        "save":form["inputSchema"]["properties"]["save"],
        "save_expect_text":form["inputSchema"]["properties"]["save_expect_text"]
    }});

    let workflow = json!({
        "name":"desktop_workflow",
        "description":"Open, fill, or save macOS forms by exact labels in one guarded call when action blocks are enabled. Group known operations up to the next decision and use return_observation:true for the final view. If a known opener is above a scrolled form, use scroll_to:\"top\" in its stage before open. If save is below the viewport, place {\"scroll_to\":\"bottom\"} at the end of fields. Use desktop_inspect_views to plan from multiple views. On uncertainty, review, or target loss, the tail stops. Never replay the applied prefix.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["stages"],"properties":{
            "stages":{"type":"array","minItems":1,"maxItems":MAX_FORM_STAGES,
                "description":format!("The combined stages may generate at most {} ordinary input steps.", ActionBlock::MAX_STEPS),
                "items":stage},
            "envelope":envelope,"return_observation":returns,"output":observation_output,
            "observe_each_stage":{"type":"boolean","default":false,
                "description":"With return_observation:true and image output, capture each open-only stage in the observed window. Start with desktop_observe. Earlier views are for planning; only the last completed view is current."},
            "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
            "monitor_id":{"type":"string","minLength":1}
        }}
    });
    [form, workflow, inspection]
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum FormField {
    Text {
        label: String,
        value: String,
    },
    Select {
        label: String,
        option: String,
    },
    Click {
        label: String,
    },
    Scroll {
        direction: FormScrollDirection,
        lines: u8,
    },
    ScrollTo(FormScrollEdge),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FormScrollDirection {
    Up,
    Down,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FormScrollEdge {
    Top,
    Bottom,
}

impl From<FormScrollEdge> for ActionBlockStep {
    fn from(edge: FormScrollEdge) -> Self {
        let key = match edge {
            FormScrollEdge::Top => "HOME",
            FormScrollEdge::Bottom => "END",
        };
        Self::PressKey {
            chord: vec![key.into()],
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FormOpener {
    Label(String),
    Target(crate::models::Target),
}

fn form_operations(
    fields: &mut serde_json::Map<String, Value>,
) -> Result<Vec<ActionBlockStep>, Value> {
    let open = fields
        .remove("open")
        .map(params::<FormOpener>)
        .transpose()?;
    let operations: Vec<FormField> = fields
        .remove("fields")
        .map(params::<Vec<FormField>>)
        .transpose()?
        .unwrap_or_default();
    let save = fields.remove("save").map(params::<String>).transpose()?;
    let expected = fields
        .remove("save_expect_text")
        .map(params::<String>)
        .transpose()?;
    let scroll_to = fields
        .remove("scroll_to")
        .map(params::<FormScrollEdge>)
        .transpose()?;
    let click = |label: String| {
        let label = label.trim();
        if label.is_empty() {
            return Err(error(-32602, "Form labels cannot be empty"));
        }
        Ok(ActionBlockStep::Click {
            target: crate::models::Target::Query(format!("label: {label}")),
            button: crate::desktop::MouseButton::Left,
            count: 1,
        })
    };
    let mut steps = Vec::new();
    steps.extend(scroll_to.map(ActionBlockStep::from));
    if let Some(open) = open {
        steps.push(match open {
            FormOpener::Label(label) => click(label)?,
            FormOpener::Target(target) => ActionBlockStep::Click {
                target,
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
        });
    }
    for operation in operations {
        match operation {
            FormField::Text { label, value } => {
                let label = label.trim();
                if label.is_empty() {
                    return Err(error(-32602, "Form labels cannot be empty"));
                }
                steps.push(ActionBlockStep::Click {
                    target: crate::models::Target::Query(format!("field_focus: {label}")),
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                });
                steps.push(ActionBlockStep::TypeText { text: value });
            }
            FormField::Select { label, option } => {
                let field = label.trim().to_owned();
                steps.push(click(label)?);
                let option = option.trim();
                if option.is_empty() {
                    return Err(error(-32602, "Form menu options cannot be empty"));
                }
                let selection = crate::models::NativeMenuSelection {
                    field,
                    option: option.to_owned(),
                };
                steps.push(ActionBlockStep::Click {
                    target: crate::models::Target::Query(format!(
                        "menu_option:{}",
                        json!(selection)
                    )),
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                });
            }
            FormField::Click { label } => steps.push(click(label)?),
            FormField::ScrollTo(edge) => steps.push(edge.into()),
            FormField::Scroll { direction, lines } => {
                if !(1..=20).contains(&lines) {
                    return Err(error(-32602, "Form scroll lines must be in [1,20]"));
                }
                let lines = i32::from(lines);
                steps.push(ActionBlockStep::Scroll {
                    target: crate::models::Target::Point(crate::desktop::NormPoint {
                        x: 0.5,
                        y: 0.5,
                    }),
                    delta: match direction {
                        FormScrollDirection::Up => lines,
                        FormScrollDirection::Down => -lines,
                    },
                });
            }
        }
    }
    if let Some(text) = expected {
        let label = save.ok_or_else(|| error(-32602, "save_expect_text requires a save label"))?;
        let confirmation = crate::models::NativeTextConfirmation {
            label,
            text: text.trim().into(),
        };
        if !confirmation.is_valid() {
            return Err(error(
                -32602,
                "Expected a nonempty save label and a single confirmation line of up to 160 characters",
            ));
        }
        steps.push(ActionBlockStep::Click {
            target: crate::models::Target::Query(format!(
                "{}{}",
                crate::models::NativeTextConfirmation::QUERY_PREFIX,
                json!(confirmation)
            )),
            button: crate::desktop::MouseButton::Left,
            count: 1,
        });
    } else {
        steps.extend(save.map(click).transpose()?);
    }
    Ok(steps)
}

fn form_steps(fields: &mut serde_json::Map<String, Value>) -> Result<ActionBlock, Value> {
    ActionBlock::new(form_operations(fields)?).map_err(control_error)
}

fn workflow_steps(fields: &mut serde_json::Map<String, Value>) -> Result<ActionBlock, Value> {
    let stages: Vec<serde_json::Map<String, Value>> = params(
        fields
            .remove("stages")
            .ok_or_else(|| error(-32602, "Expected workflow stages"))?,
    )?;
    if !(1..=MAX_FORM_STAGES).contains(&stages.len()) {
        return Err(error(
            -32602,
            format!("Expected 1 to {MAX_FORM_STAGES} workflow stages"),
        ));
    }
    let mut steps = Vec::new();
    for mut stage in stages {
        let stage_steps = form_operations(&mut stage)?;
        if !stage.is_empty() || stage_steps.is_empty() {
            return Err(error(
                -32602,
                "Each stage requires form operations and may not set observation options",
            ));
        }
        steps.extend(stage_steps);
        if steps.len() > ActionBlock::MAX_STEPS {
            break;
        }
    }
    ActionBlock::new(steps).map_err(control_error)
}

pub(super) async fn call(
    dispatcher: &Dispatcher<'_>,
    tool: &str,
    args: Value,
) -> Result<Value, Value> {
    let mut fields = args.as_object().cloned().expect("validated arguments");
    if tool != "desktop_workflow" && fields.contains_key("observe_each_stage") {
        return Err(error(
            -32602,
            "observe_each_stage requires desktop_workflow",
        ));
    }
    let stages = fields
        .remove("observe_each_stage")
        .map(params::<bool>)
        .transpose()?
        .unwrap_or(false);
    if tool == "desktop_inspect_views" {
        let views: Vec<Value> = params(
            fields
                .remove("views")
                .ok_or_else(|| error(-32602, "Expected views"))?,
        )?;
        validate_capture_fields(&fields, false)?;
        fields.insert(
            "stages".into(),
            json!(
                views
                    .into_iter()
                    .map(|open| json!({"open":open}))
                    .collect::<Vec<_>>()
            ),
        );
        return inspect(dispatcher, fields).await;
    }
    if stages {
        if tool != "desktop_workflow"
            || fields.remove("return_observation") != Some(Value::Bool(true))
        {
            return Err(error(
                -32602,
                "Stage observations require desktop_workflow and return_observation:true",
            ));
        }
        return inspect(dispatcher, fields).await;
    }
    let steps = if tool == "desktop_workflow" {
        workflow_steps(&mut fields)?
    } else {
        form_steps(&mut fields)?
    };
    validate_capture_fields(&fields, true)?;
    let mut act: Act = params(Value::Object(fields))?;
    act.steps = Some(steps);
    dispatcher.act(act).await
}

fn validate_capture_fields(
    fields: &serde_json::Map<String, Value>,
    allow_return: bool,
) -> Result<(), Value> {
    if fields.iter().any(|(key, value)| {
        value.is_null()
            || !(matches!(
                key.as_str(),
                "envelope" | "monitor_id" | "max_size" | "output"
            ) || allow_return && key == "return_observation")
    }) {
        return Err(error(-32602, "Unexpected form or capture option"));
    }
    Ok(())
}

fn navigation_steps(fields: &mut serde_json::Map<String, Value>) -> Result<ActionBlock, Value> {
    if !fields
        .get("stages")
        .and_then(Value::as_array)
        .is_some_and(|stages| {
            stages.iter().all(|stage| {
                stage
                    .as_object()
                    .is_some_and(|stage| stage.len() == 1 && stage.contains_key("open"))
            })
        })
    {
        return Err(error(-32602, "Stage observations require open-only stages"));
    }
    let block = workflow_steps(fields)?;
    if block.steps().iter().any(|step| {
        !matches!(step,
            ActionBlockStep::Click { target: crate::models::Target::Query(label), .. }
                if label.starts_with("label:") || label.starts_with("label_in:")
        )
    }) {
        return Err(error(
            -32602,
            "Stage observations require exact native labels",
        ));
    }
    Ok(block)
}

async fn inspect(
    dispatcher: &Dispatcher<'_>,
    mut fields: serde_json::Map<String, Value>,
) -> Result<Value, Value> {
    let block = navigation_steps(&mut fields)?;
    validate_capture_fields(&fields, false)?;
    let explicit_header: Option<Envelope> = fields.remove("envelope").map(params).transpose()?;
    let request = capture_params(Value::Object(fields))?;
    if request.output != ObservationOutput::Image {
        return Err(error(-32602, "Stage observations use image output"));
    }
    let (mut status, session) = dispatcher.status().await?;
    let mut header = explicit_header.unwrap_or_else(|| session.implicit(&status));
    let (original_window, observed_monitor) = session
        .views
        .lock()
        .unwrap()
        .last
        .as_ref()
        .filter(|view| {
            Some(view.id) == status.observation_id && Some(view.id) == header.observation_id
        })
        .and_then(|view| {
            let window = view.active_window.clone()?;
            (!window.id.is_empty() && window.app.is_some() && window.bounds.is_some())
                .then(|| (window, view.scope.monitor_id.clone()))
        })
        .ok_or_else(|| {
            error(
                -32602,
                "Observe the current window before inspecting several views",
            )
        })?;
    if request.monitor_id.is_some() && request.monitor_id != observed_monitor {
        return Err(error(
            -32602,
            "Stage observations cannot change the observed display",
        ));
    }
    let mut capture =
        session.inline_viewport(&status, &header, request.monitor_id, request.max_size, None)?;
    let (width, height) = capture.max_size.unwrap_or((1280, 960));
    capture.max_size = Some((width.min(1600), height.min(1200)));

    let total = block.steps().len();
    let mut stages = Vec::with_capacity(total);
    let mut images = Vec::with_capacity(total);
    for (index, step) in block.into_steps().into_iter().enumerate() {
        let update = Update::Block(ActionBlock::new(vec![step]).map_err(control_error)?);
        let reply = dispatcher
            .host
            .submit_with_options(
                Some(GrantOwner::Mcp),
                header,
                update,
                SubmitOptions::default(),
            )
            .await;
        match reply {
            Ok(SubmitReply {
                outcome: SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 1 }),
                ..
            }) => {}
            Ok(SubmitReply {
                outcome:
                    SubmissionOutcome::Block(BlockOutcome::Aborted {
                        completed_steps,
                        state,
                        reason,
                        ..
                    }),
                ..
            }) => {
                return Ok(stopped(
                    total,
                    index + completed_steps,
                    state,
                    reason.to_string(),
                ));
            }
            Ok(reply) if index == 0 => {
                return submission_result(reply, false, &session.views).await;
            }
            Err(err) if index == 0 => return Err(host_error(err)),
            _ => {
                return Ok(stopped(
                    total,
                    index,
                    status.state,
                    "The next opener was not admitted",
                ));
            }
        }
        let observed = dispatcher
            .capture_after_action(&status, &session, capture.clone())
            .await;
        let (observation, after) = match observed {
            Ok(value) => value,
            Err(_) => {
                return Ok(stopped(
                    total,
                    index + 1,
                    status.state,
                    "Stage observation unavailable",
                ));
            }
        };
        let mut meta = match observation_metadata(&observation) {
            Ok(meta) => meta,
            Err(_) => {
                return Ok(stopped(
                    total,
                    index + 1,
                    after.state,
                    "Stage metadata unavailable",
                ));
            }
        };
        let same_window = session
            .views
            .lock()
            .unwrap()
            .last
            .as_ref()
            .and_then(|view| view.active_window.as_ref())
            .is_some_and(|window| {
                original_window.id == window.id
                    && original_window.app == window.app
                    && original_window.bounds == window.bounds
            });
        if !same_window {
            session.views.lock().unwrap().last = None;
            return Ok(stopped(
                total,
                index + 1,
                after.state,
                "The original foreground window changed",
            ));
        }
        header = match params(meta["envelope"].clone()) {
            Ok(header) => header,
            Err(_) => {
                return Ok(stopped(
                    total,
                    index + 1,
                    after.state,
                    "Stage envelope unavailable",
                ));
            }
        };
        meta["stage"] = json!(index + 1);
        stages.push(meta);
        images.push(observation["content"][1].clone());
        status = after;
    }
    let mut result = stages.last().expect("nonempty inspection").clone();
    result["action"] =
        json!({"status":"completed","outcome":BlockOutcome::Completed { completed_steps:total }});
    result["stage_observations"] = json!(stages);
    let mut content = vec![json!({"type":"text","text":result.to_string()})];
    content.extend(images);
    Ok(json!({"content":content,"isError":false}))
}

fn stopped(
    total: usize,
    completed: usize,
    state: SessionState,
    reason: impl Into<String>,
) -> Value {
    tool_result(
        json!({
            "status":"aborted",
            "outcome":BlockOutcome::Aborted {
                completed_steps:completed, planned_steps:total - completed, state, reason:reason.into(),
            },
            "retryable":false,
            "next":"replan_from_observation",
        }),
        completed == 0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forms_expand_into_the_same_bounded_block_as_elementary_steps() {
        let mut args = json!({
            "open":{"label":"Edit","within":"Row 42"},
            "fields":[
                {"text":{"label":"Name","value":"Alex"}},
                {"select":{"label":"Theme","option":"Dark"}},
                {"click":{"label":"Compact layout"}}
            ],
            "save":"Apply",
            "observe":true
        });
        let fields = args.as_object_mut().unwrap();
        let block = form_steps(fields).unwrap();
        assert_eq!(fields, json!({"observe":true}).as_object().unwrap());
        assert_eq!(block.steps().len(), 7);
        assert!(matches!(
            &block.steps()[0],
            ActionBlockStep::Click { target: crate::models::Target::Query(query), .. }
                if query.starts_with("label_in:")
        ));
        assert!(matches!(
            &block.steps()[2],
            ActionBlockStep::TypeText { text } if text == "Alex"
        ));
        assert!(matches!(
            &block.steps()[1],
            ActionBlockStep::Click { target: crate::models::Target::Query(label), .. }
                if label == "field_focus: Name"
        ));
        assert!(matches!(
            &block.steps()[4],
            ActionBlockStep::Click { target: crate::models::Target::Query(label), .. }
                if label == r#"menu_option:{"field":"Theme","option":"Dark"}"#
        ));
        let mut oversized = json!({"fields": vec![
            json!({"text":{"label":"Name","value":"example"}}); ActionBlock::MAX_STEPS
        ]});
        assert!(form_steps(oversized.as_object_mut().unwrap()).is_err());
        for args in [
            json!({"open":"Preferences"}),
            json!({"open":"Preferences","fields":[]}),
        ] {
            let mut args = args;
            assert_eq!(
                form_steps(args.as_object_mut().unwrap())
                    .unwrap()
                    .steps()
                    .len(),
                1
            );
        }
        let mut empty = json!({"fields":[]});
        assert!(form_steps(empty.as_object_mut().unwrap()).is_err());
        let mut scroll = json!({"fields":[{"scroll":{"direction":"down","lines":8}}]});
        assert!(matches!(
            form_steps(scroll.as_object_mut().unwrap()).unwrap().steps(),
            [ActionBlockStep::Scroll { delta: -8, .. }]
        ));
        let mut edges = json!({
            "scroll_to":"top", "open":"Preferences",
            "fields":[{"scroll_to":"bottom"}], "save":"Apply"
        });
        let block = form_steps(edges.as_object_mut().unwrap()).unwrap();
        assert!(matches!(block.steps(), [
            ActionBlockStep::PressKey { chord: first },
            ActionBlockStep::Click { .. },
            ActionBlockStep::PressKey { chord: second },
            ActionBlockStep::Click { .. },
        ] if first == &["HOME"] && second == &["END"]));
        let mut invalid_edge = json!({"scroll_to":"left","open":"Preferences"});
        assert!(form_steps(invalid_edge.as_object_mut().unwrap()).is_err());
        let mut expected = json!({"save":"Apply","save_expect_text":"Preferences updated"});
        let block = form_steps(expected.as_object_mut().unwrap()).unwrap();
        assert!(matches!(block.steps(), [ActionBlockStep::Click {
            target: crate::models::Target::Query(query), ..
        }] if query.starts_with(crate::models::NativeTextConfirmation::QUERY_PREFIX)));
        for mut invalid in [
            json!({"save_expect_text":"Preferences updated"}),
            json!({"save":"Apply","save_expect_text":"First line\nSecond line"}),
        ] {
            assert!(form_steps(invalid.as_object_mut().unwrap()).is_err());
        }
    }

    #[test]
    fn workflow_expands_in_order_and_rejects_empty_or_oversized_stages() {
        let mut args = json!({"stages":[
            {"open":"Preferences"},
            {"fields":[{"text":{"label":"Name","value":"Alex"}}],"save":"Apply"},
            {"open":"Close"}
        ],"observe":true});
        let fields = args.as_object_mut().unwrap();
        let block = workflow_steps(fields).unwrap();
        assert_eq!(fields, json!({"observe":true}).as_object().unwrap());
        assert_eq!(block.steps().len(), 5);
        assert!(matches!(
            &block.steps()[3],
            ActionBlockStep::Click { target: crate::models::Target::Query(label), .. }
                if label == "label: Apply"
        ));
        for mut bad in [
            json!({"stages":[{"fields":[]},{"open":"Preferences"}]}),
            json!({"stages":[{"open":"Preferences","observe":true}]}),
            json!({"stages":vec![json!({"open":"Prefs"});MAX_FORM_STAGES+1]}),
            json!({"stages":vec![json!({"fields":vec![json!({"click":{"label":"Next"}});6]});MAX_FORM_STAGES]}),
        ] {
            assert!(workflow_steps(bad.as_object_mut().unwrap()).is_err());
        }
    }
}
