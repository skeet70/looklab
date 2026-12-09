// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_prep::{LocalImageKey, PrepError, SamplingSeed, SeedFile};
use looklab_samples::PriorTransformVersion;

fn key(name: &str) -> LocalImageKey {
    LocalImageKey::new(name).expect("valid file name")
}

fn seed() -> SamplingSeed {
    SamplingSeed::fresh().expect("os randomness")
}

#[test]
fn seed_file_round_trips_through_json() {
    let first = seed();
    let second = seed();
    let mut file = SeedFile::new(PriorTransformVersion::new(7));
    file.insert(key("DSCF0201.RAF"), second);
    file.insert(key("DSCF0200.RAF"), seed());
    file.insert(key("DSCF0200.RAF"), first);

    let json = file.to_json().expect("serializes");
    let parsed = SeedFile::from_json(&json).expect("parses");

    assert_eq!(parsed, file);
    assert_eq!(
        parsed.prior_transform_version(),
        PriorTransformVersion::new(7)
    );
    assert_eq!(parsed.seed_for(&key("DSCF0200.RAF")), Some(first));
    assert_eq!(parsed.seed_for(&key("DSCF0201.RAF")), Some(second));
    assert_eq!(parsed.seed_for(&key("other.RAF")), None);
    assert_eq!(parsed.entries().len(), 2);
}

#[test]
fn legacy_seed_json_preserves_all_member_replay() {
    let json = r#"{"format":"looklab-seeds/1","prior_transform_version":3,"entries":[{"key":"A.RAF","seed":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}]}"#;
    let file = SeedFile::from_json(json).unwrap();
    assert_eq!(file.members_for(&key("A.RAF")), None);
    let original: serde_json::Value = serde_json::from_str(json).unwrap();
    let roundtrip: serde_json::Value = serde_json::from_str(&file.to_json().unwrap()).unwrap();
    assert_eq!(roundtrip, original);
}

#[test]
fn exact_seed_members_round_trip_in_recorded_order() {
    let json = r#"{"format":"looklab-seeds/1","prior_transform_version":3,"entries":[{"key":"A.RAF","seed":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","accepted_jpegs":["Z.JPG","B.JPG"]}]}"#;
    let file = SeedFile::from_json(json).unwrap();
    assert_eq!(
        file.members_for(&key("A.RAF")),
        Some(&[key("Z.JPG"), key("B.JPG")][..])
    );
    let mut inserted = SeedFile::new(PriorTransformVersion::new(3));
    let seed = file.seed_for(&key("A.RAF")).unwrap();
    inserted.insert_with_members(key("A.RAF"), seed, vec![key("Z.JPG"), key("B.JPG")]);
    assert_eq!(inserted, file);
    assert_eq!(
        SeedFile::from_json(&inserted.to_json().unwrap()).unwrap(),
        file
    );
    inserted.insert(key("A.RAF"), seed);
    assert_eq!(inserted.members_for(&key("A.RAF")), None);
}

#[test]
fn exact_seed_members_reject_empty_ambiguous_or_unsafe_names() {
    for members in [
        "[]",
        r#"["A.JPG","A.JPG"]"#,
        r#"["A.JPG"," A.JPG "]"#,
        r#"["../A.JPG"]"#,
        r#"["A.RAF"]"#,
    ] {
        let json = format!(
            r#"{{"format":"looklab-seeds/1","prior_transform_version":3,"entries":[{{"key":"A.RAF","seed":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","accepted_jpegs":{members}}}]}}"#
        );
        assert!(matches!(
            SeedFile::from_json(&json),
            Err(PrepError::SeedFileEntry { index: 0 })
        ));
    }
}

#[test]
fn seed_file_entries_are_sorted() {
    let mut file = SeedFile::new(PriorTransformVersion::new(1));
    file.insert(key("B.RAF"), seed());
    file.insert(key("A.RAF"), seed());
    let names: Vec<&str> = file
        .entries()
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    assert_eq!(names, vec!["A.RAF", "B.RAF"]);
}

#[test]
fn seed_file_rejects_a_bad_format_string() {
    let json = r#"{"format":"looklab-seeds/2","prior_transform_version":1,"entries":[]}"#;
    assert!(matches!(
        SeedFile::from_json(json),
        Err(PrepError::SeedFileFormat)
    ));
}

#[test]
fn seed_file_rejects_a_bad_seed_hex() {
    let json = r#"{"format":"looklab-seeds/1","prior_transform_version":1,"entries":[{"key":"A.RAF","seed":"zz"}]}"#;
    assert!(matches!(
        SeedFile::from_json(json),
        Err(PrepError::SeedFileEntry { index: 0 })
    ));
}

#[test]
fn seed_file_rejects_a_path() {
    let json = r#"{"format":"looklab-seeds/1","prior_transform_version":1,"entries":[{"key":"../A.RAF","seed":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#;
    assert!(matches!(
        SeedFile::from_json(json),
        Err(PrepError::SeedFileEntry { index: 0 })
    ));
}

#[test]
fn fresh_seeds_come_from_the_operating_system() {
    assert_ne!(seed().as_bytes(), seed().as_bytes());
}

#[test]
fn debug_redacts_seed_bytes() {
    assert_eq!(format!("{:?}", seed()), "SamplingSeed(<redacted>)");
}
