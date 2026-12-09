// SPDX-License-Identifier: AGPL-3.0-or-later
//! Exact postcard vectors captured from the released ABI 3 prep module (build
//! id 27581642c65aed111f4e2050b2983d18137726d1c03083b22b9d89eae11936dd).
//! The public X-S10 fixture has two rendered JPEGs (one centred 16:9 crop),
//! prior version 3, seed [0x2a; 32], and a budget of 32 samples per render. Only the
//! sanitized preparation and manifest wire values are retained.

use super::*;

const PREPARE: &[u8] = include_bytes!("../tests/fixtures/abi3-prepare-response.postcard");
const MANIFEST_REQUEST: &[u8] = include_bytes!("../tests/fixtures/abi3-manifest-request.postcard");
const MANIFEST_RESPONSE: &[u8] =
    include_bytes!("../tests/fixtures/abi3-manifest-response.postcard");

fn manifest_request(images: Vec<PreparedImageView>) -> BuildManifestRequest {
    BuildManifestRequest {
        kind: ContributionKind::Library,
        intent: Intent::Native,
        render_class: RenderClass::Colour,
        monochrome_authorization: None,
        body: BodyId::new("fujifilm/x-s10").unwrap(),
        firmware: FirmwareVersionString::new("1.00").unwrap(),
        sim: SimKey::new("provia").unwrap(),
        community_snapshot_version: CommunitySnapshotVersion::new(0),
        settings: ControlSettings::new(Vec::new()).unwrap(),
        images: images
            .into_iter()
            .map(|image| ManifestImageInput {
                metadata: image.metadata,
                dr_priority: image.dr_priority,
                rerender_group: image.rerender_group,
                blob: image.blob,
                kind: BlobKind::Samples,
            })
            .collect(),
        nonce: Nonce::from_bytes([0x42; 32]),
    }
}

#[test]
fn archived_abi3_preparation_and_manifest_reproduce_byte_for_byte() {
    let Abi3Response::Prepare(prepared) = decode_module_response(PREPARE).unwrap() else {
        panic!("expected archived Prepare response");
    };
    let prepared: PrepareResponse = prepared.into();
    let [first, second] = prepared.images.as_slice() else {
        panic!("expected the two archived renders");
    };
    assert!(first.rerender_group.is_some());
    assert_eq!(first.rerender_group, second.rerender_group);
    for image in &prepared.images {
        assert_eq!(image.metadata.model.as_deref(), Some("X-S10"));
        assert_eq!(image.dr_priority, None);
        assert!(
            image
                .removed
                .iter()
                .any(|field| field == "Body serial number")
        );
        assert_eq!(looklab_samples::decode(&image.blob).unwrap().n(), 23);
    }

    let mut request = manifest_request(prepared.images);
    let request_bytes =
        postcard::to_allocvec(&Abi3BuildManifestRequest::try_from(&request).unwrap()).unwrap();
    assert_eq!(request_bytes, MANIFEST_REQUEST);

    let Abi3Response::BuildManifest(response) = decode_module_response(MANIFEST_RESPONSE).unwrap()
    else {
        panic!("expected archived BuildManifest response");
    };
    let archived: BuildManifestResponse = response.into();
    assert_eq!(archived.version, 5);
    let current = looklab_prep_module::dispatch(
        Function::BuildManifest.id(),
        &postcard::to_allocvec(&request).unwrap(),
    );
    let Response::BuildManifest(current) = decode_module_response(&current).unwrap() else {
        panic!("expected current BuildManifest response");
    };
    assert_eq!(
        current, archived,
        "ABI 3 canonical manifest, hash and challenge"
    );

    // A module that predates DR Priority cannot silently omit that evidence.
    request.images[0].dr_priority = Some(DrPriorityEvidence {
        selector: Some(1),
        auto_strength: Some(2),
        fixed_strength: None,
    });
    assert!(Abi3BuildManifestRequest::try_from(&request).is_err());
}
