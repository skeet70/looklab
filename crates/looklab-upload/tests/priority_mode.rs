// SPDX-License-Identifier: AGPL-3.0-or-later
mod common;

use common::{Fixture, compact_limits, manifest};
use looklab_upload::{
    BlobKind, ControlEntry, ControlKey, ControlSettings, DrPriorityEvidence, EnvelopeError,
    EnvelopeParts, LookSettings, ManifestImage, ManifestMetadata, PendingMode, SendManifest,
    StepIndex, Tagged, VERSION, VERSION_V4, VERSION_V6, canonical_manifest_bytes,
    canonical_manifest_bytes_for, encode_envelope_versioned, manifest_hash, manifest_hash_bytes,
    parse_envelope_strict, parse_manifest_versioned,
};

fn evidence() -> DrPriorityEvidence {
    DrPriorityEvidence {
        selector: Some(1),
        auto_strength: Some(2),
        fixed_strength: None,
    }
}

#[test]
fn ordinary_manifest_has_original_bytes() {
    let image = ManifestImage {
        meta: ManifestMetadata {
            make: None,
            model: None,
            firmware: None,
            lens_model: None,
            focal_length_mm: None,
            iso: None,
            shutter_seconds: None,
            aperture_f_number: None,
            exposure_compensation_ev: None,
            as_shot_wb: None,
            capture_month: None,
            software: None,
            render_tag: None,
            render_tag_malformed: false,
            look: None,
        },
        rerender_group: None,
        blob_sha256: [0xab; 32],
        blob_kind: BlobKind::Samples,
    };
    let mut manifest = manifest(vec![image]);
    manifest.settings = ControlSettings::new(vec![]).unwrap();
    let mut expected = vec![0, 0, 0, 0, 13];
    expected.extend_from_slice(b"fujifilm/x-t5\x042.10\x0eclassic_chrome");
    expected.extend_from_slice(&[0, 0, 1]); // snapshot, settings count, image count
    expected.extend_from_slice(&[0; 16]); // 15 metadata fields, then rerender group
    expected.extend_from_slice(&[0xab; 32]);
    expected.push(0); // Samples
    assert_eq!(canonical_manifest_bytes(&manifest), expected);
    assert_eq!(canonical_manifest_bytes_for(&manifest, None), expected);
    assert_eq!(manifest_hash(&manifest), manifest_hash_bytes(&expected));
    for version in [VERSION_V4, VERSION] {
        let (decoded, mode) =
            parse_manifest_versioned(version, &expected, &compact_limits()).unwrap();
        assert_eq!(decoded, manifest);
        assert_eq!(mode, None);
    }
}

#[test]
fn priority_extension_is_signed_and_retains_conflicting_ordinary_raw_tags() {
    let mut f = Fixture::new();
    f.manifest.settings = ControlSettings::new(vec![]).unwrap();
    f.manifest.images[0].meta.look = Some(LookSettings {
        development_dynamic_range: Some(Tagged {
            raw: 400,
            value: Some(400),
        }),
        highlight_tone: Some(Tagged {
            raw: 0,
            value: Some(0.0),
        }),
        ..LookSettings::default()
    });
    let mode = PendingMode::DynamicRangePriority(vec![evidence(); 2]);
    let base = canonical_manifest_bytes(&f.manifest);
    let full = canonical_manifest_bytes_for(&f.manifest, Some(&mode));
    assert_eq!(&full[..base.len()], base.as_slice());
    assert_eq!(
        &full[base.len()..],
        &[6, 0, 2, 1, 1, 1, 2, 0, 1, 1, 1, 2, 0]
    );
    let hash = manifest_hash_bytes(&full);
    assert_ne!(hash, manifest_hash(&f.manifest));
    let send = SendManifest::canonical(vec![hash]).unwrap();
    let bytes = encode_envelope_versioned(
        &EnvelopeParts {
            nonce: f.nonce,
            send_manifest: &send,
            manifest: &f.manifest,
            session_signature: &f.session_signature,
            pow: &f.pow,
            serial: None,
            blobs: &f.blobs,
        },
        Some(&mode),
    );
    let envelope = parse_envelope_strict(&bytes, &compact_limits()).unwrap();
    assert_eq!(envelope.version, VERSION_V6);
    assert_eq!(envelope.pending_mode, Some(mode));
    assert_eq!(envelope.manifest, f.manifest);
    assert_eq!(envelope.manifest_hash(), hash);
    assert_eq!(envelope.manifest_bytes, full);

    // Changing only the evidence to another otherwise valid homogeneous mode
    // must fail the send-manifest association.
    let mut changed = bytes.clone();
    let send_len = u32::from_le_bytes(changed[40..44].try_into().unwrap()) as usize;
    let extension = 48 + send_len + base.len();
    changed[extension + 6] = 1;
    changed[extension + 11] = 1;
    assert!(matches!(
        parse_envelope_strict(&changed, &compact_limits()),
        Err(EnvelopeError::BatchNotInSendManifest)
    ));
    let mut downgraded = bytes;
    downgraded[6..8].copy_from_slice(&VERSION.to_le_bytes());
    assert!(matches!(
        parse_envelope_strict(&downgraded, &compact_limits()),
        Err(EnvelopeError::ManifestTrailingBytes { .. })
    ));
}

#[test]
fn rejects_missing_or_inconsistent_priority_extensions() {
    let mut f = Fixture::new();
    f.manifest.settings = ControlSettings::new(vec![]).unwrap();
    let base = canonical_manifest_bytes(&f.manifest);
    let mode = PendingMode::DynamicRangePriority(vec![evidence(); 2]);
    let full = canonical_manifest_bytes_for(&f.manifest, Some(&mode));
    let limits = compact_limits();
    assert!(parse_manifest_versioned(VERSION_V6, &base, &limits).is_err());
    assert!(parse_manifest_versioned(VERSION, &full, &limits).is_err());
    assert!(parse_manifest_versioned(VERSION_V4, &full, &limits).is_err());
    assert!(parse_manifest_versioned(VERSION_V6, &full[..full.len() - 1], &limits).is_err());
    for offset in 0..3 {
        // marker, variant, count
        let mut changed = full.clone();
        changed[base.len() + offset] = 9;
        assert!(parse_manifest_versioned(VERSION_V6, &changed, &limits).is_err());
    }
    let mut trailing = full.clone();
    trailing.push(0);
    assert!(parse_manifest_versioned(VERSION_V6, &trailing, &limits).is_err());
    let absent = DrPriorityEvidence {
        selector: None,
        auto_strength: None,
        fixed_strength: None,
    };
    for invalid in [
        vec![],
        vec![evidence()],
        vec![absent; 2],
        vec![evidence(), absent],
        vec![
            evidence(),
            DrPriorityEvidence {
                auto_strength: Some(1),
                ..evidence()
            },
        ],
    ] {
        let bytes = canonical_manifest_bytes_for(
            &f.manifest,
            Some(&PendingMode::DynamicRangePriority(invalid)),
        );
        assert!(parse_manifest_versioned(VERSION_V6, &bytes, &limits).is_err());
    }
    for key in ["dynamic_range", "highlight_tone", "shadow_tone"] {
        f.manifest.settings = ControlSettings::new(vec![ControlEntry::declared(
            ControlKey::new(key).unwrap(),
            StepIndex::new(0),
        )])
        .unwrap();
        let bytes = canonical_manifest_bytes_for(&f.manifest, Some(&mode));
        assert!(parse_manifest_versioned(VERSION_V6, &bytes, &limits).is_err());
    }
}
