//! Optimize presets are referred to by name (`web`, `small-jpeg`, …) in automations.

use snapshotty_automations::{
    Automation, AutomationChainIssueReason, AutomationChainValidator, AutomationConvertConfig,
    AutomationMissingField, AutomationRunEnvironment, AutomationSource, AutomationStep,
    AutomationStepAction, AutomationTomlCodec, OptimizeImageFormat,
};

struct PlainEnvironment;
impl AutomationRunEnvironment for PlainEnvironment {}

fn automation_with(config: AutomationConvertConfig) -> Automation {
    Automation::new(
        "Shrink",
        AutomationSource::Input,
        vec![AutomationStep::new(AutomationStepAction::Convert(config))],
    )
}

fn convert_config(a: &Automation) -> AutomationConvertConfig {
    match a.steps[0].action() {
        Some(AutomationStepAction::Convert(c)) => c.clone(),
        other => panic!("expected a convert step, got {other:?}"),
    }
}

#[test]
fn a_named_preset_survives_toml_and_json() {
    let cfg = AutomationConvertConfig {
        optimize_preset: Some("under-500kb".into()),
        ..Default::default()
    };
    let automation = automation_with(cfg.clone());

    let toml = AutomationTomlCodec::encode(std::slice::from_ref(&automation), None);
    assert!(toml.contains("optimize_preset = \"under-500kb\""), "{toml}");
    let back = AutomationTomlCodec::decode(&toml, None, None).unwrap();
    assert!(back.warnings.is_empty(), "{:?}", back.warnings);
    assert_eq!(
        convert_config(&back.automations.unwrap()[0])
            .optimize_preset
            .as_deref(),
        Some("under-500kb")
    );

    let json = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json["optimizePreset"], "under-500kb");
    let from_json: AutomationConvertConfig = serde_json::from_value(json).unwrap();
    assert_eq!(from_json.optimize_preset.as_deref(), Some("under-500kb"));
}

#[test]
fn hand_written_names_are_normalized_and_bad_ones_are_reported() {
    let toml =
        AutomationTomlCodec::encode(&[automation_with(AutomationConvertConfig::default())], None);
    let pure: String = toml
        .lines()
        .filter(|l| !l.starts_with("data = "))
        .collect::<Vec<_>>()
        .join("\n");

    // The `optimize_preset` key belongs to the convert step's table, so put it after its quality.
    let with_value = |value: &str| {
        let marker = "quality = ";
        let at = pure.find(marker).expect("convert step has a quality line");
        let line_end = pure[at..].find('\n').map_or(pure.len(), |n| at + n);
        format!(
            "{}\noptimize_preset = \"{value}\"{}",
            &pure[..line_end],
            &pure[line_end..]
        )
    };

    let shouting = AutomationTomlCodec::decode(&with_value(" WEB "), None, None).unwrap();
    assert!(shouting.warnings.is_empty(), "{:?}", shouting.warnings);
    assert_eq!(
        convert_config(&shouting.automations.unwrap()[0])
            .optimize_preset
            .as_deref(),
        Some("web")
    );

    // An old-style uuid (never mapped to anything) and an unknown name are warnings, not errors.
    for bad in ["550e8400-e29b-41d4-a716-446655440000", "balanced"] {
        let parsed = AutomationTomlCodec::decode(&with_value(bad), None, None).unwrap();
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.contains("optimize_preset") && w.contains("web")),
            "no helpful warning for {bad}: {:?}",
            parsed.warnings
        );
        assert_eq!(
            convert_config(&parsed.automations.unwrap()[0]).optimize_preset,
            None
        );
    }
}

#[test]
fn old_recipes_with_a_preset_uuid_still_load() {
    let cfg: AutomationConvertConfig = serde_json::from_value(serde_json::json!({
        "format": "webp",
        "quality": 70,
        "optimizePresetID": "550e8400-e29b-41d4-a716-446655440000"
    }))
    .unwrap();
    assert_eq!(cfg.quality, 70);
    assert_eq!(cfg.optimize_preset, None);
}

#[test]
fn the_default_environment_knows_every_shared_preset() {
    let env = PlainEnvironment;
    let web = env.optimize_settings("web").expect("web preset");
    assert_eq!(web.format, OptimizeImageFormat::Webp);
    assert_eq!(web.quality_percent, 80);

    let capped = env
        .optimize_settings("under-1mb")
        .expect("under-1mb preset");
    assert_eq!(capped.max_file_size_bytes, Some(1000 * 1024));

    assert_eq!(
        env.optimize_settings("lossless").unwrap().format,
        OptimizeImageFormat::Png
    );
    assert!(env.optimize_settings("no-such-preset").is_none());
}

#[test]
fn an_unknown_preset_name_is_reported_by_the_validator() {
    let missing = |name: Option<&str>| {
        AutomationChainValidator::validate(&automation_with(AutomationConvertConfig {
            optimize_preset: name.map(str::to_string),
            ..Default::default()
        }))
        .iter()
        .any(|issue| {
            issue.reason
                == AutomationChainIssueReason::MissingConfig(AutomationMissingField::OptimizePreset)
        })
    };
    assert!(missing(Some("no-such-preset")));
    assert!(!missing(Some("web")));
    assert!(!missing(None));
}
