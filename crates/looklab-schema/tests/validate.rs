// SPDX-License-Identifier: AGPL-3.0-or-later
//! Validation tests for the shipped data files and each schema rule.

use looklab_schema::{
    ControlDefault, ErrorKind, FirmwarePlacement, FirmwareRange, FirmwareVersion, Makernote,
    MakernoteValue, MappingStatus, NativeSim, Rational, ScalarValue, Tolerated, apply_epoch_range,
    apply_sim_mapping, split_provisional_versions, validate_body, validate_control_schema,
    validate_interface_profile,
};

const HEADER: &str =
    "body: test/body\nepochs:\n  - id: 1\n    firmware: { from: \"1.00\", to: \"1.99\" }\n";

fn schema_with(control: &str) -> String {
    format!(
        "{HEADER}    native_sims: []\n    exposure_modes: []\n    controls:\n{control}    solve_plan: []\n"
    )
}

fn kinds(control: &str) -> Vec<ErrorKind> {
    validate_control_schema(&schema_with(control))
        .unwrap_err()
        .into_iter()
        .map(|error| error.kind)
        .collect()
}

fn has_kind(kinds: &[ErrorKind], expected: &ErrorKind) -> bool {
    kinds.iter().any(|kind| kind == expected)
}

#[test]
fn shipped_files_validate() {
    let schema =
        validate_control_schema(include_str!("../../../data/bodies/fujifilm-x-t5.yaml")).unwrap();
    assert_eq!(schema.body.as_str(), "fujifilm/x-t5");
    assert_eq!(schema.epochs.len(), 1);

    let body = validate_body(include_str!("../../../data/bodies/fujifilm-x-t5.body.yaml")).unwrap();
    assert_eq!(body.id.as_str(), "fujifilm/x-t5");
    assert_eq!(body.mapping_status, MappingStatus::Provisional);

    let profile = validate_interface_profile(include_str!(
        "../../../data/interfaces/example-app-lut3d-v1.yaml"
    ))
    .unwrap();
    assert_eq!(profile.id.as_str(), "example-app/lut3d-v1");
    assert_eq!(profile.limits.max_bytes, 8_388_608);
}

#[test]
fn exposure_compensation_steps_are_thirds() {
    let schema =
        validate_control_schema(include_str!("../../../data/bodies/fujifilm-x-t5.yaml")).unwrap();
    let control = schema.epochs[0]
        .controls
        .iter()
        .find(|control| control.key.as_str() == "exposure_compensation")
        .unwrap();
    assert_eq!(control.steps(), -9..=9);
    assert_eq!(control.value_at(1), Some(Rational::new(1, 3).unwrap()));
}

#[test]
fn preserves_exact_yaml_decimals() {
    let yaml = schema_with(
        "      - key: n\n        type: decimal\n        range: [0.0, 9007199254740993.0]\n        step: 1\n        default: 9007199254740993.0\n",
    );
    let schema = validate_control_schema(&yaml).unwrap();
    let control = &schema.epochs[0].controls[0];
    let exact = Rational::parse("9007199254740993").unwrap();
    assert_eq!(control.range.as_ref().unwrap().max, exact);
    assert_eq!(control.default, ControlDefault::Number(exact));

    let yaml = schema_with(
        "      - key: n\n        type: decimal\n        range: [0.0, 1.0]\n        step: 0.00000000000000001\n        default: 0.10000000000000001\n",
    );
    let schema = validate_control_schema(&yaml).unwrap();
    let control = &schema.epochs[0].controls[0];
    assert_eq!(
        control.step,
        Some(Rational::parse("0.00000000000000001").unwrap())
    );
    assert_eq!(
        control.default,
        ControlDefault::Number(Rational::parse("0.10000000000000001").unwrap())
    );
    assert_ne!(
        control.default,
        ControlDefault::Number(Rational::new(1, 10).unwrap())
    );
}

#[test]
fn preserves_exact_tolerated_values() {
    let yaml = schema_with(
        "      - key: n\n        type: int\n        range: [0, 9007199254740993]\n        step: 1\n        default: 0\n        spatial: true\n        tolerated: [9007199254740993.0]\n",
    );
    let schema = validate_control_schema(&yaml).unwrap();
    let control = &schema.epochs[0].controls[0];
    assert_eq!(
        control.tolerated,
        Some(Tolerated::Values(vec![ScalarValue::Number(
            Rational::parse("9007199254740993").unwrap()
        )]))
    );
}

#[test]
fn rejects_numeric_default_of_wrong_type() {
    let kinds = kinds(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: off\n",
    );
    assert!(has_kind(
        &kinds,
        &ErrorKind::InvalidValue { expected: "number" }
    ));
}

#[test]
fn rejects_default_out_of_range() {
    let yaml = schema_with(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 5\n",
    );
    let errors = validate_control_schema(&yaml).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.kind == ErrorKind::DefaultOutOfRange
                && error.path == "epochs[0].controls[0].default")
    );
}

#[test]
fn rejects_default_not_on_step() {
    let kinds = kinds(
        "      - key: n\n        type: decimal\n        range: [0.0, 1.0]\n        step: 0.5\n        default: 0.3\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::NotOnStep));
}

#[test]
fn rejects_range_endpoint_not_on_step() {
    let kinds = kinds(
        "      - key: n\n        type: decimal\n        range: [0.1, 1.0]\n        step: 0.5\n        default: 0.5\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::NotOnStep));
}

#[test]
fn rejects_enum_default_not_in_values() {
    let kinds =
        kinds("      - key: n\n        type: enum\n        values: [a, b]\n        default: c\n");
    assert!(has_kind(&kinds, &ErrorKind::EnumDefaultNotInValues));
}

#[test]
fn rejects_unknown_affects_vocabulary() {
    let kinds = kinds(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n        affects: [color]\n",
    );
    assert!(has_kind(
        &kinds,
        &ErrorKind::UnknownAffect {
            value: "color".to_owned()
        }
    ));
}

#[test]
fn rejects_look_affecting_without_affects() {
    let kinds = kinds(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n        look_affecting: true\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::AffectsRequired));
}

#[test]
fn rejects_spatial_without_tolerated() {
    let kinds = kinds(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n        spatial: true\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::SpatialToleratedRequired));
}

#[test]
fn rejects_missing_decimal_step() {
    let kinds = kinds(
        "      - key: n\n        type: decimal\n        range: [0.0, 1.0]\n        default: 0.0\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::MissingField { field: "step" }));
}

#[test]
fn rejects_zero_step() {
    let kinds = kinds(
        "      - key: n\n        type: decimal\n        range: [0.0, 1.0]\n        step: 0\n        default: 0.0\n",
    );
    assert!(has_kind(&kinds, &ErrorKind::StepNotPositive));
}

#[test]
fn rejects_field_not_allowed_for_type() {
    let kinds = kinds(
        "      - key: n\n        type: enum\n        values: [a]\n        range: [0, 1]\n        default: a\n",
    );
    assert!(has_kind(
        &kinds,
        &ErrorKind::FieldNotAllowed {
            field: "range",
            control_type: looklab_schema::ControlType::Enum,
        }
    ));
}

#[test]
fn rejects_duplicate_control_keys() {
    let kinds = kinds(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n",
    );
    assert!(has_kind(
        &kinds,
        &ErrorKind::DuplicateKey {
            key: "n".to_owned()
        }
    ));
}

#[test]
fn rejects_duplicate_sim_keys() {
    let yaml = format!(
        "{HEADER}    native_sims:\n      - key: s\n        look: a\n        makernote: {{ tag: T, value: 1 }}\n      - key: s\n        look: b\n        makernote: {{ tag: T, value: 2 }}\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n"
    );
    let errors = validate_control_schema(&yaml).unwrap_err();
    assert!(errors.iter().any(|error| matches!(
        &error.kind,
        ErrorKind::DuplicateKey { key } if key == "s"
    )));
}

#[test]
fn rejects_duplicate_exposure_mode_keys() {
    let yaml = format!(
        "{HEADER}    native_sims: []\n    exposure_modes:\n      - key: dr100\n      - key: dr100\n    controls: []\n    solve_plan: []\n"
    );
    let errors = validate_control_schema(&yaml).unwrap_err();
    assert!(errors.iter().any(|error| matches!(
        &error.kind,
        ErrorKind::DuplicateKey { key } if key == "dr100"
    )));
}

#[test]
fn nominal_exposure_offset_must_be_finite() {
    let schema = |offset: &str| {
        format!(
            "{HEADER}    native_sims: []\n    exposure_modes:\n      - key: dr200\n        nominal_offset_ev: {offset}\n    controls: []\n    solve_plan: []\n"
        )
    };
    let valid = validate_control_schema(&schema("1.0")).unwrap();
    assert_eq!(
        valid.epochs[0].exposure_modes[0].nominal_offset_ev.ev(),
        1.0
    );
    for invalid in [".nan", ".inf", "-.inf", "unknown"] {
        assert!(validate_control_schema(&schema(invalid)).is_err());
    }
}

#[test]
fn an_exposure_mode_has_one_nominal_offset_across_epochs() {
    let first = "    native_sims: []\n    exposure_modes:\n      - key: dr200\n        nominal_offset_ev: 1\n    controls: []\n    solve_plan: []\n";
    let second = "  - id: 2\n    firmware: { from: \"2.00\", to: \"2.99\" }\n";
    assert!(validate_control_schema(&format!("{HEADER}{first}{second}{first}")).is_ok());
    let changed = first.replace("nominal_offset_ev: 1", "nominal_offset_ev: 2");
    assert!(validate_control_schema(&format!("{HEADER}{first}{second}{changed}")).is_err());
}

#[test]
fn nominal_offset_editor_preserves_other_schema_fields_and_explicit_zero() {
    use looklab_schema::{
        ExposureModeKey, NominalExposureOffset, ProposalKind, apply_nominal_exposure_offsets,
        schema_proposal_summary, validate_proposal,
    };
    let epoch = "    native_sims: []\n    exposure_modes:\n      - key: dr100\n      - key: dr200\n      - key: dr400\n    controls:\n      - key: highlight_tone\n        type: decimal\n        range: [-2, 4]\n        step: 1/2\n        default: 0\n        look_affecting: true\n        affects: [tone]\n    solve_plan: []\n";
    let base = format!(
        "{HEADER}{epoch}  - id: 2\n    firmware: {{ from: \"2.00\", to: \"2.99\" }}\n{epoch}"
    );
    let changes = [("dr100", 0.0), ("dr200", 1.0), ("dr400", 2.0)]
        .into_iter()
        .map(|(key, ev)| {
            (
                ExposureModeKey::new(key).unwrap(),
                NominalExposureOffset::try_from(ev).unwrap(),
            )
        })
        .collect();
    let proposed = apply_nominal_exposure_offsets(&base, &changes).unwrap();
    let validated = validate_proposal(ProposalKind::SchemaChange, &proposed).unwrap();
    let summary = schema_proposal_summary(&validated, Some(&base), &proposed);
    assert!(
        summary
            .details
            .iter()
            .any(|line| line.contains("dr100: implicit 0 EV → +0 EV"))
    );
    assert!(
        summary
            .details
            .iter()
            .any(|line| line.contains("dr200: implicit 0 EV → +1 EV"))
    );
    let mut actual: serde_norway::Value = serde_norway::from_str(&proposed).unwrap();
    for epoch in actual["epochs"].as_sequence_mut().unwrap() {
        for (mode, ev) in epoch["exposure_modes"]
            .as_sequence_mut()
            .unwrap()
            .iter_mut()
            .zip([0.0, 1.0, 2.0])
        {
            let offset = mode
                .as_mapping_mut()
                .unwrap()
                .remove("nominal_offset_ev")
                .unwrap();
            assert_eq!(offset.as_f64(), Some(ev));
        }
    }
    assert_eq!(
        actual,
        serde_norway::from_str::<serde_norway::Value>(&base).unwrap()
    );
}

#[test]
fn rejects_inverted_firmware_range() {
    let yaml = "body: test/body\nepochs:\n  - id: 1\n    firmware: { from: \"2.00\", to: \"1.00\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n";
    let errors = validate_control_schema(yaml).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.kind == ErrorKind::FirmwareRangeInverted)
    );
}

#[test]
fn rejects_overlapping_firmware_ranges() {
    let yaml = "body: test/body\nepochs:\n  - id: 1\n    firmware: { from: \"1.00\", to: \"2.00\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n  - id: 2\n    firmware: { from: \"1.50\", to: \"3.00\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n";
    let errors = validate_control_schema(yaml).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.kind == ErrorKind::FirmwareRangeOverlap)
    );
}

#[test]
fn rejects_epochs_listed_out_of_firmware_order() {
    let yaml = "body: test/body\nepochs:\n  - id: 1\n    firmware: { from: \"3.00\", to: \"3.99\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n  - id: 2\n    firmware: { from: \"1.00\", to: \"1.99\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n";
    let errors = validate_control_schema(yaml).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.kind == ErrorKind::FirmwareRangeOrder)
    );
}

const TWO_EPOCHS: &str = "body: test/body\nepochs:\n  - id: 1\n    firmware: { from: \"1.00\", to: \"1.99\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n  - id: 2\n    firmware: { from: \"3.00\", to: \"3.99\" }\n    native_sims: []\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n";

fn placement(yaml: &str, firmware: &str) -> Option<(u32, FirmwarePlacement)> {
    validate_control_schema(yaml)
        .unwrap()
        .resolve_firmware(firmware)
        .map(|resolved| (resolved.epoch.id, resolved.placement))
}

#[test]
fn firmware_resolves_to_its_epoch_or_provisionally_to_the_nearest() {
    assert_eq!(
        placement(TWO_EPOCHS, "1.50"),
        Some((1, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(TWO_EPOCHS, "3.99"),
        Some((2, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(TWO_EPOCHS, "2.50"),
        Some((1, FirmwarePlacement::Gap))
    );
    assert_eq!(
        placement(TWO_EPOCHS, "4.10"),
        Some((2, FirmwarePlacement::Above))
    );
    assert_eq!(
        placement(TWO_EPOCHS, "0.90"),
        Some((1, FirmwarePlacement::Below))
    );
    assert_eq!(placement(TWO_EPOCHS, "not a version"), None);
}

#[test]
fn an_epoch_range_extends_or_splits_off_its_provisional_versions() {
    let range = |from: &str, to: &str| FirmwareRange {
        from: from.parse().unwrap(),
        to: to.parse().unwrap(),
    };
    let version = |text: &str| text.parse::<FirmwareVersion>().unwrap();
    let extended = apply_epoch_range(TWO_EPOCHS, 1, &range("0.90", "2.50")).unwrap();
    assert_eq!(
        placement(&extended, "0.90"),
        Some((1, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(&extended, "2.50"),
        Some((1, FirmwarePlacement::InRange))
    );
    // An extension keeps the declared range and never reaches another epoch.
    assert!(apply_epoch_range(TWO_EPOCHS, 1, &range("1.10", "2.50")).is_err());
    assert!(apply_epoch_range(TWO_EPOCHS, 1, &range("1.00", "3.10")).is_err());

    let split = split_provisional_versions(
        TWO_EPOCHS,
        1,
        &[
            version("0.90"),
            version("2.10"),
            version("2.50"),
            version("1.50"),
        ],
    )
    .unwrap();
    // New epochs take the next unused ids and are listed in firmware order.
    assert_eq!(
        validate_control_schema(&split)
            .unwrap()
            .epochs
            .iter()
            .map(|epoch| epoch.id)
            .collect::<Vec<_>>(),
        [3, 1, 4, 2]
    );
    assert_eq!(
        placement(&split, "0.90"),
        Some((3, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(&split, "2.10"),
        Some((4, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(&split, "2.50"),
        Some((4, FirmwarePlacement::InRange))
    );
    assert_eq!(
        placement(&split, "1.50"),
        Some((1, FirmwarePlacement::InRange))
    );
    assert!(split_provisional_versions(TWO_EPOCHS, 1, &[version("1.50")]).is_err());
}

#[test]
fn rejects_solve_plan_unknown_control() {
    let yaml = format!(
        "{HEADER}    native_sims: []\n    exposure_modes: []\n    controls:\n      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n    solve_plan:\n      - stage: tone\n        controls: [missing]\n"
    );
    let errors = validate_control_schema(&yaml).unwrap_err();
    assert!(errors.iter().any(|error| matches!(
        &error.kind,
        ErrorKind::SolvePlanUnknownControl { key } if key == "missing"
    )));
}

#[test]
fn rejects_solve_plan_repeating_a_control() {
    let yaml = format!(
        "{HEADER}    native_sims: []\n    exposure_modes: []\n    controls:\n      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n    solve_plan:\n      - stage: tone\n        controls: [n]\n      - stage: color\n        controls: [n]\n"
    );
    let errors = validate_control_schema(&yaml).unwrap_err();
    assert!(errors.iter().any(|error| matches!(
        &error.kind,
        ErrorKind::SolvePlanDuplicateControl { key } if key == "n"
    )));
}

#[test]
fn rejects_unknown_fields() {
    let schema = schema_with(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: 0\n        bogus: 1\n",
    );
    assert!(validate_control_schema(&schema).is_err());
    assert!(
        validate_body(
            "id: a/b\nmake: A\nmodel: B\nkind: camera\ncapabilities: { in_camera_raw_conversion: true, jpeg_color_spaces: [srgb], heif: false }\nstatus: active\nmapping_status: provisional\nbogus: 1\n"
        )
        .is_err()
    );

    let profile = include_str!("../../../data/interfaces/example-app-lut3d-v1.yaml")
        .replace("    sizes: [17, 33]", "    sizes: [17, 33]\n    bogus: 1");
    assert!(validate_interface_profile(&profile).is_err());
}

#[cfg(feature = "fs")]
#[test]
fn shipped_directory_validates() {
    let errors =
        looklab_schema::validate_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data")).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

const INTERFACE: &str = include_str!("../../../data/interfaces/example-app-lut3d-v1.yaml");

#[test]
fn interface_lut_sides_and_node_counts_are_bounded() {
    let errors =
        validate_interface_profile(&INTERFACE.replace("sizes: [17, 33]", "sizes: [70000]"))
            .unwrap_err();
    assert_eq!(errors[0].path, "accepts[0].sizes[0]");

    let errors = validate_interface_profile(
        &INTERFACE.replace("sizes: [17, 33]", "sizes: [17, 33, 65, 129, 256]"),
    )
    .unwrap_err();
    assert_eq!(errors[0].path, "accepts[0].sizes");

    let errors =
        validate_interface_profile(&INTERFACE.replace("points_max: 256", "points_max: 70000"))
            .unwrap_err();
    assert_eq!(errors[0].path, "accepts[2].points_max");

    validate_interface_profile(INTERFACE).expect("the shipped profile");
}

#[test]
fn yaml_anchors_are_rejected_at_every_entry_point() {
    let body = "id: a/b\nmake: A\nmodel: B\nexif_aliases: &names [B]\nkind: camera\ncapabilities: { in_camera_raw_conversion: true, jpeg_color_spaces: [srgb], heif: false }\nstatus: active\nmapping_status: provisional\n";
    assert!(validate_body(body).is_err());

    let schema = schema_with(
        "      - key: n\n        type: int\n        range: [0, 4]\n        step: 1\n        default: &d 0\n",
    );
    assert!(validate_control_schema(&schema).is_err());

    let profile = INTERFACE.replace("max_bytes: 8388608", "max_bytes: &limit 8388608");
    assert!(validate_interface_profile(&profile).is_err());
}

#[test]
fn a_collection_over_the_node_bound_is_rejected() {
    let aliases: Vec<String> = (0..4100).map(|index| format!("a{index}")).collect();
    let body = format!(
        "id: a/b\nmake: A\nmodel: B\nexif_aliases: [{}]\nkind: camera\ncapabilities: {{ in_camera_raw_conversion: true, jpeg_color_spaces: [srgb], heif: false }}\nstatus: active\nmapping_status: provisional\n",
        aliases.join(", ")
    );
    assert!(validate_body(&body).is_err());
}

#[test]
fn a_mapping_applies_into_its_epoch_and_the_document_still_validates() {
    let schema = include_str!("../../../data/bodies/fujifilm-x-t5.yaml");
    let from: FirmwareVersion = "1.00".parse().expect("firmware");
    let sim = NativeSim {
        key: "reala_ace".try_into().expect("sim key"),
        look: "reala-ace".try_into().expect("look"),
        makernote: Makernote {
            tag: "FilmMode".try_into().expect("tag"),
            value: MakernoteValue(1792),
        },
        monochrome: false,
    };
    let updated = apply_sim_mapping(schema, 1, &from, None, &sim).expect("applied");
    let parsed = validate_control_schema(&updated).expect("the updated document validates");
    let reala = parsed.epochs[0]
        .native_sims
        .iter()
        .find(|candidate| candidate.key.as_str() == "reala_ace")
        .expect("the new sim");
    assert_eq!(reala.look.as_str(), "reala-ace");
    assert_eq!(reala.makernote.value, MakernoteValue(1792));
    assert_eq!(parsed.epochs[0].native_sims.len(), 12);
}

#[test]
fn a_native_sim_marks_a_monochrome_render() {
    let yaml = format!(
        "{HEADER}    native_sims:\n      - key: acros\n        look: acros\n        makernote: {{ tag: Saturation, value: 0x0500 }}\n        monochrome: true\n      - key: provia\n        look: provia\n        makernote: {{ tag: FilmMode, value: 0x0000 }}\n    exposure_modes: []\n    controls: []\n    solve_plan: []\n"
    );
    let schema = validate_control_schema(&yaml).expect("the schema validates");
    let epoch = &schema.epochs[0];
    let acros = epoch.native_sim(&"acros".try_into().expect("sim key"));
    assert!(acros.is_some_and(|sim| sim.monochrome));
    assert!(
        epoch
            .native_sim(&"provia".try_into().expect("sim key"))
            .is_some_and(|sim| !sim.monochrome)
    );

    let text = serde_norway::to_string(acros.expect("the acros entry")).expect("serializes");
    let round_tripped: NativeSim = serde_norway::from_str(&text).expect("round-trips");
    assert_eq!(&round_tripped, acros.expect("the acros entry"));
}

#[test]
fn a_mapping_for_another_firmware_range_is_rejected() {
    let schema = include_str!("../../../data/bodies/fujifilm-x-t5.yaml");
    let from: FirmwareVersion = "2.00".parse().expect("firmware");
    let sim = NativeSim {
        key: "reala_ace".try_into().expect("sim key"),
        look: "reala-ace".try_into().expect("look"),
        makernote: Makernote {
            tag: "FilmMode".try_into().expect("tag"),
            value: MakernoteValue(1792),
        },
        monochrome: false,
    };
    let errors = apply_sim_mapping(schema, 1, &from, None, &sim).unwrap_err();
    assert_eq!(errors[0].path, "firmware_from");

    let errors = apply_sim_mapping(schema, 9, &from, None, &sim).unwrap_err();
    assert_eq!(errors[0].path, "epoch");
}
