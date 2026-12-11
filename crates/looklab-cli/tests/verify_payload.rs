// SPDX-License-Identifier: AGPL-3.0-or-later
//! `looklab verify-payload` against a locally built upload: the prep module
//! under wasmtime, a software ECDSA P-256 authenticator and a HAR.

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::LazyLock;

use assert_cmd::Command;
use base64::Engine as _;
use jpeg_encoder::{ColorType, Encoder};
use looklab_color::RgbSpace;
use looklab_prep::{Image3, PrepParams, decode_jpeg};
use looklab_prep_module::{
    Function, ModuleError, PrepareRequest, PreparedImageView, PriorTransformSpec, Response,
};
use looklab_upload::{
    BatchManifest, BlobKind, BodyId, CardDeclaration, Challenge, CommunitySnapshotVersion,
    ContributionKind, ControlEntry, ControlKey, ControlSettings, EnvelopeParts, FirmwareId,
    FirmwareVersion, FirmwareVersionString, Intent, MAGIC, ManifestHash, ManifestImage,
    MonochromeAuthorization, Nonce, POW_K, PendingMode, PowParams, RawSerial, RenderClass,
    RequestDomain, RerenderGroupId, SendManifest, SessionPublicKey, SessionSignature,
    SettingSource, SimKey, StepIndex, Tagged, VERSION, VERSION_V4, VERSION_V6, WebAuthnAssertion,
    canonical_manifest_bytes, canonical_manifest_bytes_for, canonical_send_manifest_bytes,
    encode_envelope_versioned, manifest_hash, manifest_hash_bytes, parse_render_tag,
    request_digest, send_manifest_hash, solve,
};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Instance, Memory, Module, Store, TypedFunc};

const ORIGIN: &str = "https://looklab.test";
const RP_ID: &str = "looklab.test";
const SEED: [u8; 32] = [0x10; 32];
const PRIOR_VERSION: u32 = 3;
const CREDENTIAL: &[u8] = b"credential-alpha";
const OTHER_CREDENTIAL: &[u8] = b"credential-beta";
const PASSKEY_SEED: [u8; 32] = [7; 32];
const SESSION_SEED: [u8; 32] = [9; 32];
const OTHER_SESSION_SEED: [u8; 32] = [10; 32];
const SESSION_NONCE: [u8; 32] = [0x24; 32];
const SESSION_TOKEN: [u8; 32] = [0x31; 32];
/// The signed Unix time a recorded bodyless request carries.
const HEADER_TIME: i64 = 1_760_000_000;
const OTHER_SESSION_TOKEN: [u8; 32] = [0x32; 32];
const BODY: &str = "fujifilm/x-s10";
const FIRMWARE: &str = "1.00";
const CONFIRMATION_FIRMWARE: &str = "owner-reported-1.00";
const SIM: &str = "provia";
const POW: PowParams = PowParams {
    memory_kib: 8,
    iterations: 1,
    difficulty_bits_per_image: 0.0,
};

#[derive(Clone)]
struct Fixture {
    dir: PathBuf,
    data: PathBuf,
    module: PathBuf,
    raw: PathBuf,
    jpegs: Vec<PathBuf>,
    seeds: PathBuf,
    images: Vec<PreparedImageView>,
}

fn fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| build_fixture_in("verify-payload", None));
    &FIXTURE
}

const CARD_TAG: &str = "looklab-card/1 fw=acme-sim/2.0.1 look=provia@1.0.0 cid=0123456789abcdef";
const MONO_CARD_TAG: &str =
    "looklab-card/1 fw=acme-sim/2.0.1 look=acros@1.0.0 cid=0123456789abcdef";

fn card_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> =
        LazyLock::new(|| build_fixture_in("verify-payload-card", Some(CARD_TAG)));
    &FIXTURE
}

fn mono_card_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> =
        LazyLock::new(|| build_fixture_in("verify-payload-card-mono", Some(MONO_CARD_TAG)));
    &FIXTURE
}

/// One full-frame render and one centred 16:9 crop of the same RAW.
fn cropped_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        build_fixture("verify-payload-cropped", None, |renders| {
            let decoded = decode_jpeg(&renders[0]).expect("decode render");
            let width = decoded.image.width;
            let height = decoded.image.height;
            let crop_height = width * 9 / 16;
            let y0 = (height - crop_height) / 2;
            let mut data = Vec::with_capacity((width * crop_height) as usize);
            for y in y0..y0 + crop_height {
                for x in 0..width {
                    data.push(decoded.image.data[(y * width + x) as usize]);
                }
            }
            let cropped = Image3::new(width, crop_height, data).expect("cropped image");
            renders[0] = splice_exif(&renders[0], &jpeg_from_image(&cropped, 0.9));
        })
    });
    &FIXTURE
}

/// Two colour renders of one RAW: identical EXIF apart from the film simulation.
fn simulation_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        build_fixture("verify-payload-simulations", None, |renders| {
            renders[1] = with_fuji_tag(&renders[1], 0x1401, 0x0600);
        })
    });
    &FIXTURE
}

/// A fixture whose second render reports firmware 1.10 while the RAW reports 1.00.
fn render_firmware_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        build_fixture("verify-payload-render-firmware", None, |renders| {
            renders[1] = with_software_firmware(&renders[1], "1.10");
        })
    });
    &FIXTURE
}

/// A fixture whose second render's makernotes select Acros.
fn monochrome_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        build_fixture("verify-payload-monochrome", None, |renders| {
            renders[1] = with_fuji_tag(&renders[1], 0x1003, 0x0500);
        })
    });
    &FIXTURE
}

/// Preserve the ordinary DR and tone tags, but add conflicting priority evidence
/// by repurposing the fixture's otherwise unused warning tags.
fn priority_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        build_fixture("verify-payload-priority", None, |renders| {
            for render in renders {
                *render = rewrite_fuji_tag(render, 0x1300, 0x1443, 1);
                *render = rewrite_fuji_tag(render, 0x1301, 0x1444, 2);
            }
        })
    });
    &FIXTURE
}

fn simulation_batches(fixture: &Fixture) -> (Site, Site) {
    (
        Site::from_fixture(fixture).only(&[0]),
        Site::from_fixture(fixture)
            .only(&[1])
            .with_sim("classic_chrome"),
    )
}

fn assert_upload_passes(fixture: &Fixture, site: &Site, name: &str) {
    let har = har_path(&format!("{name}-control"), &default_har(site).json());
    let state = state_path(&format!("{name}-control"));
    let (success, output) = run(fixture, &[har.as_path()], &state);
    assert!(success, "the control upload does not verify: {output}");
}

/// A fixture whose schema maps no makernote tag for `color_chrome_effect`.
fn declared_fixture() -> &'static Fixture {
    static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
        let fixture = build_fixture_in("verify-payload-declared", None);
        let schema_path = fixture.data.join("bodies/fujifilm-x-s10.yaml");
        let schema = std::fs::read_to_string(&schema_path).expect("schema");
        let unmapped = schema.replace(
            "        makernote: { tag: ColorChromeEffect, values: { off: 0, weak: 32, strong: 64 } }\n",
            "",
        );
        assert_ne!(unmapped, schema, "the mapping line moved");
        std::fs::write(&schema_path, unmapped).expect("schema without the mapping");
        fixture
    });
    &FIXTURE
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn build_fixture_in(name: &str, render_tag: Option<&str>) -> Fixture {
    build_fixture(name, render_tag, |_| {})
}

fn build_fixture(
    name: &str,
    render_tag: Option<&str>,
    adjust: impl FnOnce(&mut Vec<Vec<u8>>),
) -> Fixture {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let workspace = workspace_root();
    let fixture = workspace.join("fixtures/cache/fujifilm-x-s10.raf");
    let raw = std::fs::read(&fixture).unwrap_or_else(|error| {
        panic!(
            "read {}: {error}; run tools/fetch-fixtures.sh",
            fixture.display()
        )
    });
    let raw_path = dir.join("fujifilm-x-s10.raf");
    std::fs::write(&raw_path, &raw).expect("RAW copy");

    let embedded = raf_jpeg(&raw);
    let decoded = decode_jpeg(&embedded).expect("the embedded JPEG decodes");
    let untagged = vec![
        embedded.clone(),
        splice_exif(&embedded, &jpeg_from_image(&decoded.image, 0.7)),
    ];
    let mut renders: Vec<Vec<u8>> = match render_tag {
        Some(token) => untagged
            .iter()
            .map(|jpeg| with_render_tag(jpeg, token))
            .collect(),
        None => untagged,
    };
    adjust(&mut renders);
    let jpegs: Vec<PathBuf> = ["render-a.jpg", "render-b.jpg"]
        .iter()
        .map(|name| dir.join(name))
        .collect();
    for (path, bytes) in jpegs.iter().zip(&renders) {
        std::fs::write(path, bytes).expect("JPEG copy");
    }

    let data = dir.join("data");
    std::fs::create_dir_all(data.join("bodies")).expect("data directory");
    let body = std::fs::read_to_string(workspace.join("data/bodies/fujifilm-x-t5.body.yaml"))
        .expect("body entity")
        .replace("id: fujifilm/x-t5", "id: fujifilm/x-s10")
        .replace("model: X-T5", "model: X-S10")
        .replace("exif_aliases: [X-T5]", "exif_aliases: [X-S10]");
    std::fs::write(data.join("bodies/fujifilm-x-s10.body.yaml"), body).expect("body copy");
    let schema = std::fs::read_to_string(workspace.join("data/bodies/fujifilm-x-t5.yaml"))
        .expect("control schema")
        .replace("body: fujifilm/x-t5", "body: fujifilm/x-s10");
    std::fs::write(data.join("bodies/fujifilm-x-s10.yaml"), schema).expect("schema copy");

    std::fs::create_dir_all(data.join("manuals")).expect("manuals directory");
    let manual = std::fs::read_to_string(workspace.join("data/manuals/fujifilm-x-t5.yaml"))
        .expect("manual catalog")
        .replace("id: fujifilm/x-t5", "id: fujifilm/x-s10")
        .replace("model: X-T5", "model: X-S10");
    std::fs::write(data.join("manuals/fujifilm-x-s10.yaml"), manual).expect("manual copy");

    let seeds = dir.join("seeds.json");
    let seed_text = format!(
        "{{\"format\":\"looklab-seeds/1\",\"prior_transform_version\":{PRIOR_VERSION},\"entries\":[{{\"key\":\"fujifilm-x-s10.raf\",\"seed\":\"{}\"}}]}}",
        hex(&SEED)
    );
    std::fs::write(&seeds, seed_text).expect("seed file");

    let module = module();
    let images = prepare(&module, &raw, &renders);
    Fixture {
        dir,
        data,
        module,
        raw: raw_path,
        jpegs,
        seeds,
        images,
    }
}

fn module() -> PathBuf {
    static MODULE: LazyLock<PathBuf> = LazyLock::new(verified_module);
    MODULE.clone()
}

fn verified_module() -> PathBuf {
    const SCRIPT: &str = "site/scripts/wasm-assets.sh";
    let root = workspace_root();
    let output = ProcessCommand::new("sh")
        .current_dir(&root)
        .args([SCRIPT, "--prep"])
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "run `nix develop -c sh {SCRIPT} --prep` in {}: {error}",
                root.display()
            )
        });
    assert!(
        output.status.success(),
        "the prep module could not be built; run `nix develop -c sh {SCRIPT} --prep` in {}:\n{}{}",
        root.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let wasm = root.join("site/generated/wasm/looklab_prep_module.wasm");
    assert!(
        wasm.is_file(),
        "{} is missing; run `nix develop -c sh {SCRIPT} --prep`",
        wasm.display()
    );
    wasm
}

/// The JPEG preview embedded in a RAF: offset at 0x54, length at 0x58, big-endian.
fn raf_jpeg(raw: &[u8]) -> Vec<u8> {
    let offset = u32::from_be_bytes(raw[0x54..0x58].try_into().expect("offset")) as usize;
    let length = u32::from_be_bytes(raw[0x58..0x5c].try_into().expect("length")) as usize;
    raw[offset..offset + length].to_vec()
}

fn exif_segment(jpeg: &[u8]) -> Option<&[u8]> {
    let mut index = 2;
    while index + 4 <= jpeg.len() {
        if jpeg[index] != 0xff {
            return None;
        }
        let marker = jpeg[index + 1];
        if marker == 0xda || marker == 0xd9 {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([jpeg[index + 2], jpeg[index + 3]]));
        if marker == 0xe1 && jpeg.get(index + 4..index + 10)? == b"Exif\0\0" {
            return Some(&jpeg[index..index + 2 + length]);
        }
        index += 2 + length;
    }
    None
}

fn splice_exif(original: &[u8], render: &[u8]) -> Vec<u8> {
    let Some(segment) = exif_segment(original) else {
        return render.to_vec();
    };
    let mut out = Vec::with_capacity(render.len() + segment.len());
    out.extend_from_slice(&render[..2]);
    out.extend_from_slice(segment);
    out.extend_from_slice(&render[2..]);
    out
}

fn with_render_tag(jpeg: &[u8], token: &str) -> Vec<u8> {
    let segment = exif_segment(jpeg).expect("EXIF segment");
    let start = segment.as_ptr() as usize - jpeg.as_ptr() as usize;
    let tiff = &segment[10..];
    let little = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        other => panic!("unknown TIFF byte order {other:?}"),
    };
    let read_u16 = |at: usize| {
        let bytes: [u8; 2] = tiff[at..at + 2].try_into().expect("two bytes");
        if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    };
    let read_u32 = |at: usize| {
        let bytes: [u8; 4] = tiff[at..at + 4].try_into().expect("four bytes");
        if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };

    let mut payload = b"ASCII\0\0\0".to_vec();
    payload.extend_from_slice(token.as_bytes());

    let ifd0 = read_u32(4) as usize;
    let count0 = read_u16(ifd0) as usize;
    let mut exif_ifd = None;
    for index in 0..count0 {
        let at = ifd0 + 2 + index * 12;
        if read_u16(at) == 0x8769 {
            exif_ifd = Some(read_u32(at + 8) as usize);
        }
    }
    let ifd = exif_ifd.unwrap_or(ifd0);
    let count = read_u16(ifd) as usize;
    let mut chosen = None;
    for index in 0..count {
        let at = ifd + 2 + index * 12;
        let offset = read_u32(at + 8) as usize;
        if read_u16(at) == 0x9286
            && read_u16(at + 2) == 7
            && read_u32(at + 4) as usize >= payload.len()
            && offset + payload.len() <= tiff.len()
        {
            chosen = Some((at, offset));
            break;
        }
    }
    let (entry, offset) = chosen.expect("a UserComment entry with room for the tag");

    let mut tagged = jpeg.to_vec();
    let base = start + 10;
    let put_u16 = |out: &mut [u8], at: usize, value: u16| {
        let bytes = if little {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        out[at..at + 2].copy_from_slice(&bytes);
    };
    put_u16(&mut tagged, base + entry, 0x9286);
    put_u16(&mut tagged, base + entry + 2, 7);
    let length = if little {
        (payload.len() as u32).to_le_bytes()
    } else {
        (payload.len() as u32).to_be_bytes()
    };
    tagged[base + entry + 4..base + entry + 8].copy_from_slice(&length);
    tagged[base + offset..base + offset + payload.len()].copy_from_slice(&payload);
    tagged
}

/// Sets a Fujifilm makernote `u16` tag in a JPEG's EXIF.
fn with_fuji_tag(jpeg: &[u8], tag: u16, value: u16) -> Vec<u8> {
    rewrite_fuji_tag(jpeg, tag, tag, value)
}

fn rewrite_fuji_tag(jpeg: &[u8], tag: u16, new_tag: u16, value: u16) -> Vec<u8> {
    let segment = exif_segment(jpeg).expect("EXIF segment");
    let start = segment.as_ptr() as usize - jpeg.as_ptr() as usize;
    let tiff = &segment[10..];
    let little = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        other => panic!("unknown TIFF byte order {other:?}"),
    };
    let read_u16 = |at: usize| {
        let bytes: [u8; 2] = tiff[at..at + 2].try_into().expect("two bytes");
        if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    };
    let read_u32 = |at: usize| {
        let bytes: [u8; 4] = tiff[at..at + 4].try_into().expect("four bytes");
        if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };

    let ifd0 = read_u32(4) as usize;
    let count0 = read_u16(ifd0) as usize;
    let mut directories = vec![ifd0];
    for index in 0..count0 {
        let at = ifd0 + 2 + index * 12;
        if read_u16(at) == 0x8769 {
            directories.push(read_u32(at + 8) as usize);
        }
    }
    for directory in directories {
        let count = read_u16(directory) as usize;
        for index in 0..count {
            let at = directory + 2 + index * 12;
            if read_u16(at) != 0x927c || read_u16(at + 2) != 7 {
                continue;
            }
            let length = read_u32(at + 4) as usize;
            let offset = read_u32(at + 8) as usize;
            let note = &tiff[offset..offset + length];
            assert!(note.starts_with(b"FUJIFILM"), "the MakerNote is Fujifilm's");
            let start_of = u32::from_le_bytes(note[8..12].try_into().expect("four bytes"));
            let start_of = start_of as usize;
            let entries = u16::from_le_bytes(note[start_of..start_of + 2].try_into().expect("two"));
            for entry in 0..usize::from(entries) {
                let at = start_of + 2 + entry * 12;
                if u16::from_le_bytes(note[at..at + 2].try_into().expect("two bytes")) != tag {
                    continue;
                }
                assert_eq!(
                    u16::from_le_bytes(note[at + 2..at + 4].try_into().expect("two bytes")),
                    3,
                    "a u16 tag"
                );
                assert_eq!(
                    u32::from_le_bytes(note[at + 4..at + 8].try_into().expect("four bytes")),
                    1,
                    "a single value"
                );
                let mut patched = jpeg.to_vec();
                let base = start + 10 + offset;
                patched[base + at..base + at + 2].copy_from_slice(&new_tag.to_le_bytes());
                patched[base + at + 8..base + at + 10].copy_from_slice(&value.to_le_bytes());
                return patched;
            }
            panic!("the Fujifilm makernote has no tag {tag:#06x}");
        }
    }
    panic!("EXIF has no MakerNote");
}

/// Rewrites the `Ver1.00` token of the fixture JPEG's EXIF `Software` tag.
fn with_software_firmware(jpeg: &[u8], firmware: &str) -> Vec<u8> {
    let segment = exif_segment(jpeg).expect("EXIF segment");
    let start = segment.as_ptr() as usize - jpeg.as_ptr() as usize;
    let token = b"Ver1.00";
    let at = segment
        .windows(token.len())
        .position(|window| window == token)
        .expect("the Software tag's Ver token");
    let replacement = format!("Ver{firmware}");
    assert_eq!(replacement.len(), token.len(), "the token keeps its length");
    let mut patched = jpeg.to_vec();
    patched[start + at..start + at + token.len()].copy_from_slice(replacement.as_bytes());
    patched
}

fn jpeg_from_image(image: &Image3, exposure: f64) -> Vec<u8> {
    let codes: Vec<u8> = image
        .data
        .iter()
        .flat_map(|rgb| {
            rgb.map(|channel| {
                let linear = (f64::from(channel) * exposure).clamp(0.0, 1.0);
                (RgbSpace::Srgb.encode(linear) * 255.0).round() as u8
            })
        })
        .collect();
    let mut bytes = Vec::new();
    Encoder::new(&mut bytes, 92)
        .encode(
            &codes,
            image.width as u16,
            image.height as u16,
            ColorType::Rgb,
        )
        .expect("JPEG encodes");
    bytes
}

fn prepare(module: &Path, raw: &[u8], jpegs: &[Vec<u8>]) -> Vec<PreparedImageView> {
    let request = PrepareRequest {
        raw: raw.to_vec(),
        jpegs: jpegs.to_vec(),
        prior: PriorTransformSpec::CameraMatrices {
            version: PRIOR_VERSION,
        },
        seed: SEED,
        params: PrepParams::default(),
    };
    let input = postcard::to_allocvec(&request).expect("prepare request encodes");
    let output = call_module(module, Function::Prepare.id(), &input);
    let (result, rest) = postcard::take_from_bytes::<Result<Response, ModuleError>>(&output)
        .expect("module response decodes");
    assert!(rest.is_empty(), "module response has trailing bytes");
    match result.expect("preparation succeeds") {
        Response::Prepare(response) => response.images,
        other => panic!("unexpected module response {other:?}"),
    }
}

fn call_module(module_path: &Path, fn_id: u32, input: &[u8]) -> Vec<u8> {
    let engine = Engine::default();
    let module = Module::from_file(&engine, module_path).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).expect("module has no imports");
    let memory: Memory = instance
        .get_memory(&mut store, "memory")
        .expect("module exports memory");
    let alloc: TypedFunc<u32, u32> = instance
        .get_typed_func(&mut store, "ll_alloc")
        .expect("ll_alloc is exported");
    let free: TypedFunc<(u32, u32), ()> = instance
        .get_typed_func(&mut store, "ll_free")
        .expect("ll_free is exported");
    let call: TypedFunc<(u32, u32, u32), u64> = instance
        .get_typed_func(&mut store, "ll_call")
        .expect("ll_call is exported");

    let in_ptr = alloc
        .call(&mut store, input.len() as u32)
        .expect("allocation succeeds");
    memory
        .write(&mut store, in_ptr as usize, input)
        .expect("input is written");
    let packed = call
        .call(&mut store, (fn_id, in_ptr, input.len() as u32))
        .expect("call succeeds");
    free.call(&mut store, (in_ptr, input.len() as u32))
        .expect("input frees");
    let out_ptr = (packed >> 32) as u32;
    let out_len = (packed & u64::from(u32::MAX)) as u32;
    let mut output = vec![0u8; out_len as usize];
    memory
        .read(&store, out_ptr as usize, &mut output)
        .expect("output is read");
    free.call(&mut store, (out_ptr, out_len))
        .expect("output frees");
    output
}

/// The fixture's makernotes: DR100, neutral tones, Saturation 0, WB shift 0/0, EC 0,
/// grain off, clarity 0, noise reduction 0, FilmMode provia.
fn settings() -> ControlSettings {
    let entries = [
        "dynamic_range",
        "highlight_tone",
        "shadow_tone",
        "color",
        "color_chrome_effect",
        "color_chrome_fx_blue",
        "wb_shift_r",
        "wb_shift_b",
        "exposure_compensation",
        "grain",
        "grain_size",
        "clarity",
        "noise_reduction",
    ]
    .into_iter()
    .map(|key| {
        ControlEntry::reproduced(
            ControlKey::new(key).expect("control key"),
            StepIndex::new(0),
        )
    })
    .collect();
    ControlSettings::new(entries).expect("unique settings")
}

/// The settings the schema derives for one prepared render, with applicable values.
fn derived_control_settings(fixture: &Fixture, index: usize) -> ControlSettings {
    derived_settings(fixture, index, None, None)
}

fn derived_card_settings(fixture: &Fixture, index: usize, family: &str) -> ControlSettings {
    derived_settings(fixture, index, Some(family), Some(true))
}

fn derived_settings(
    fixture: &Fixture,
    index: usize,
    family_override: Option<&str>,
    monochrome_override: Option<bool>,
) -> ControlSettings {
    let yaml = std::fs::read_to_string(fixture.data.join("bodies/fujifilm-x-s10.yaml"))
        .expect("control schema");
    let schema = looklab_schema::validate_control_schema(&yaml).expect("schema validates");
    let metadata = &fixture.images[index].metadata;
    let firmware = metadata.firmware.as_deref().expect("firmware");
    let epoch = schema.resolve_firmware(firmware).expect("epoch").epoch;
    let values = looklab_schema::MakernoteValues::from(metadata);
    let classification =
        looklab_schema::classify_render(epoch, &values).expect("the render classifies");
    let family = match family_override {
        Some(family) => looklab_schema::LookId::new(family).expect("family"),
        None => classification.family.clone(),
    };
    let monochrome = monochrome_override
        .unwrap_or(classification.render_class == looklab_schema::RenderClass::Monochrome);
    let reach = looklab_schema::applicable_controls(epoch, &family);
    let (derived, _) =
        looklab_schema::settings_from_makernote_for(&schema, epoch.id, &family, &values);
    let mut entries: Vec<ControlEntry> = derived
        .entries()
        .iter()
        .map(|setting| ControlEntry::reproduced(setting.key.clone(), StepIndex::new(setting.step)))
        .collect();
    let required = reach
        .mapped
        .iter()
        .chain(&reach.unmapped)
        .chain(monochrome.then_some(&reach.spatial).into_iter().flatten());
    for key in required {
        if !entries.iter().any(|entry| &entry.key == key) {
            entries.push(ControlEntry::declared(key.clone(), StepIndex::new(0)));
        }
    }
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    ControlSettings::new(entries).expect("unique settings")
}

/// The verifier arguments a monochrome batch needs: its authorization and declarations.
fn monochrome_extra(fixture: &Fixture) -> Vec<String> {
    let settings = derived_control_settings(fixture, 1);
    let mut args = vec![
        "--monochrome-authorization".to_owned(),
        "model-development-180-days".to_owned(),
    ];
    for entry in settings
        .entries()
        .iter()
        .filter(|entry| entry.source == SettingSource::Declared)
    {
        args.push("--declare-setting".to_owned());
        args.push(format!("{}={}", entry.key, entry.step.get()));
    }
    args
}

fn card_extra(fixture: &Fixture, family: &str) -> Vec<String> {
    let settings = derived_card_settings(fixture, 0, family);
    let mut args = vec![
        "--monochrome-authorization".to_owned(),
        "model-development-180-days".to_owned(),
    ];
    for entry in settings
        .entries()
        .iter()
        .filter(|entry| entry.source == SettingSource::Declared)
    {
        args.push("--declare-setting".to_owned());
        args.push(format!("{}={}", entry.key, entry.step.get()));
    }
    args
}

#[derive(Clone)]
struct Site {
    manifest: BatchManifest,
    pending_mode: Option<PendingMode>,
    blobs: Vec<Vec<u8>>,
    credential_id: Vec<u8>,
    origin: String,
    rp_id: String,
    client_extra: Option<(String, Value)>,
    extensions: Option<Vec<(String, i64)>>,
    /// The sign-in assertion's challenge, when a test overrides it.
    challenge: Option<Challenge>,
    serial: Option<Vec<u8>>,
    nonce: Nonce,
    sign_in_nonce: Nonce,
    session_seed: [u8; 32],
    certified_seed: [u8; 32],
    token: [u8; 32],
}

impl Site {
    fn new() -> Self {
        Self::from_fixture(fixture())
    }

    fn from_fixture(fixture: &Fixture) -> Self {
        let images = fixture
            .images
            .iter()
            .map(|image| ManifestImage {
                meta: image.metadata.clone(),
                rerender_group: image.rerender_group.map(RerenderGroupId::new),
                blob_sha256: sha256(&image.blob),
                blob_kind: BlobKind::Samples,
            })
            .collect();
        Self {
            manifest: BatchManifest {
                kind: ContributionKind::Library,
                intent: Intent::Native,
                render_class: RenderClass::Colour,
                monochrome_authorization: None,
                body: BodyId::new(BODY).expect("body id"),
                firmware_version: FirmwareVersionString::new(FIRMWARE).expect("firmware"),
                sim_key: SimKey::new(SIM).expect("sim key"),
                community_snapshot_version: CommunitySnapshotVersion::SHIPPED,
                settings: settings(),
                images,
            },
            pending_mode: None,
            blobs: fixture
                .images
                .iter()
                .map(|image| image.blob.clone())
                .collect(),
            credential_id: CREDENTIAL.to_vec(),
            origin: ORIGIN.to_owned(),
            rp_id: RP_ID.to_owned(),
            client_extra: None,
            extensions: None,
            challenge: None,
            serial: None,
            nonce: Nonce::from_bytes([0x42; 32]),
            sign_in_nonce: Nonce::from_bytes(SESSION_NONCE),
            session_seed: SESSION_SEED,
            certified_seed: SESSION_SEED,
            token: SESSION_TOKEN,
        }
    }

    fn with_nonce(mut self, nonce: Nonce) -> Self {
        self.nonce = nonce;
        self
    }

    fn with_intent(mut self, intent: Intent) -> Self {
        self.manifest.intent = intent;
        self
    }

    fn only(mut self, indices: &[usize]) -> Self {
        let images = indices
            .iter()
            .map(|&index| self.manifest.images[index].clone())
            .collect();
        let blobs = indices
            .iter()
            .map(|&index| self.blobs[index].clone())
            .collect();
        self.manifest.images = images;
        if let Some(PendingMode::DynamicRangePriority(evidence)) = self.pending_mode.as_mut() {
            *evidence = indices.iter().map(|&index| evidence[index]).collect();
        }
        self.blobs = blobs;
        self
    }

    fn with_sim(mut self, sim: &str) -> Self {
        self.manifest.sim_key = SimKey::new(sim).expect("sim key");
        self
    }

    fn with_settings(mut self, settings: ControlSettings) -> Self {
        self.manifest.settings = settings;
        self
    }

    fn with_priority(mut self, fixture: &Fixture) -> Self {
        self.pending_mode = Some(PendingMode::DynamicRangePriority(
            fixture
                .images
                .iter()
                .map(|image| image.dr_priority.expect("DR Priority"))
                .collect(),
        ));
        self.manifest.settings = ControlSettings::new(
            self.manifest
                .settings
                .entries()
                .iter()
                .filter(|setting| {
                    !matches!(
                        setting.key.as_str(),
                        "dynamic_range" | "highlight_tone" | "shadow_tone"
                    )
                })
                .cloned()
                .collect(),
        )
        .expect("unique settings");
        self
    }

    fn hash(&self) -> ManifestHash {
        manifest_hash_bytes(&canonical_manifest_bytes_for(
            &self.manifest,
            self.pending_mode.as_ref(),
        ))
    }

    fn with_monochrome(mut self, sim: &str) -> Self {
        self.manifest.render_class = RenderClass::Monochrome;
        self.manifest.monochrome_authorization =
            Some(MonochromeAuthorization::ModelDevelopment180Days);
        self.manifest.sim_key = SimKey::new(sim).expect("sim key");
        self
    }

    fn with_credential(mut self, credential: &[u8]) -> Self {
        self.credential_id = credential.to_vec();
        self
    }

    fn with_session_seed(mut self, seed: [u8; 32]) -> Self {
        self.session_seed = seed;
        self
    }

    fn with_certified_seed(mut self, seed: [u8; 32]) -> Self {
        self.certified_seed = seed;
        self
    }

    fn with_extra_key(mut self, key: &str, value: Value) -> Self {
        self.client_extra = Some((key.to_owned(), value));
        self
    }

    fn with_extensions(mut self, entries: &[(&str, i64)]) -> Self {
        self.extensions = Some(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
        );
        self
    }

    fn with_origin(mut self, origin: &str) -> Self {
        self.origin = origin.to_owned();
        self
    }

    fn with_rp_id(mut self, rp_id: &str) -> Self {
        self.rp_id = rp_id.to_owned();
        self
    }

    fn with_challenge(mut self, challenge: Challenge) -> Self {
        self.challenge = Some(challenge);
        self
    }

    fn with_firmware(mut self, firmware: &str) -> Self {
        self.manifest.firmware_version = FirmwareVersionString::new(firmware).expect("firmware");
        self
    }

    fn with_serial(mut self, serial: &[u8]) -> Self {
        self.serial = Some(serial.to_vec());
        self
    }

    fn with_declared_color_chrome_effect(mut self, step: i64) -> Self {
        let mut entries = self.manifest.settings.entries().to_vec();
        entries.retain(|entry| entry.key.as_str() != "color_chrome_effect");
        entries.push(ControlEntry::declared(
            ControlKey::new("color_chrome_effect").expect("control key"),
            StepIndex::new(step),
        ));
        self.manifest.settings = ControlSettings::new(entries).expect("unique settings");
        self
    }

    fn with_hidden_setting(mut self) -> Self {
        let mut entries = self.manifest.settings.entries().to_vec();
        entries.push(ControlEntry::reproduced(
            ControlKey::new("hidden").expect("control key"),
            StepIndex::new(12_345),
        ));
        self.manifest.settings = ControlSettings::new(entries).expect("unique settings");
        self
    }

    fn with_positive_zero_tone(mut self) -> Self {
        if let Some(look) = self.manifest.images[0].meta.look.as_mut() {
            look.highlight_tone = Some(Tagged {
                raw: 0,
                value: Some(0.0),
            });
        }
        self
    }

    fn reversed(mut self) -> Self {
        self.manifest.images.reverse();
        self.blobs.reverse();
        self
    }

    fn token_string(&self) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.token)
    }

    fn certified_public_key(&self) -> SessionPublicKey {
        let key = SigningKey::from_slice(&self.certified_seed).expect("valid P-256 scalar");
        let encoded = key.verifying_key().to_sec1_point(false);
        SessionPublicKey::from_slice(encoded.as_bytes()).expect("uncompressed SEC1 point")
    }

    fn sign(&self, challenge: &Challenge) -> SessionSignature {
        let key = SigningKey::from_slice(&self.session_seed).expect("valid P-256 scalar");
        let signature: Signature = key.sign(challenge.as_bytes());
        SessionSignature::from_slice(&signature.to_bytes()).expect("64-byte ECDSA signature")
    }

    fn sign_in_body(&self) -> Vec<u8> {
        self.sign_in_body_with(self.sign_in_challenge())
    }

    fn sign_in_challenge(&self) -> Challenge {
        self.challenge.unwrap_or_else(|| {
            Challenge::for_sign_in(
                &self.sign_in_nonce,
                &request_digest(RequestDomain::Session, &[]),
                self.certified_public_key().as_bytes(),
            )
        })
    }

    fn sign_in_body_with(&self, challenge: Challenge) -> Vec<u8> {
        let assertion = assertion(
            &challenge,
            &self.origin,
            &self.rp_id,
            &self.credential_id,
            self.client_extra.as_ref(),
            self.extensions.as_deref(),
        );
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        serde_json::to_vec(&json!({
            "nonce": engine.encode(self.sign_in_nonce.as_bytes()),
            "credential_id": engine.encode(&assertion.credential_id),
            "authenticator_data": engine.encode(&assertion.authenticator_data),
            "client_data_json": engine.encode(&assertion.client_data_json),
            "signature": engine.encode(&assertion.signature),
            "public_key": self.certified_public_key().to_base64url(),
        }))
        .expect("sign-in body JSON")
    }

    fn body(&self) -> Vec<u8> {
        let nonce = self.nonce;
        let send = SendManifest::canonical(vec![self.hash()]).expect("send manifest");
        let challenge = Challenge::for_send(&nonce, &send_manifest_hash(&send));
        let signature = self.sign(&challenge);
        self.body_with(&nonce, &send, &signature)
    }

    fn body_with(
        &self,
        nonce: &Nonce,
        send: &SendManifest,
        signature: &SessionSignature,
    ) -> Vec<u8> {
        let challenge = Challenge::new(nonce, &self.hash());
        let pow = solve(&challenge, self.manifest.images.len() as u32, &POW, 0)
            .expect("proof-of-work solves");
        let serial = self
            .serial
            .as_deref()
            .map(|ascii| RawSerial::from_envelope_ascii(ascii).expect("valid serial"));
        let parts = EnvelopeParts {
            nonce: *nonce,
            send_manifest: send,
            manifest: &self.manifest,
            session_signature: signature,
            pow: &pow,
            serial: serial.as_ref(),
            blobs: &self.blobs,
        };
        encode_envelope_versioned(&parts, self.pending_mode.as_ref())
    }
}

fn assertion(
    challenge: &Challenge,
    origin: &str,
    rp_id: &str,
    credential_id: &[u8],
    extra: Option<&(String, Value)>,
    extensions: Option<&[(String, i64)]>,
) -> WebAuthnAssertion {
    let mut client_data_json = format!(
        "{{\"type\":\"webauthn.get\",\"challenge\":\"{}\",\"origin\":{},\"crossOrigin\":false",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(challenge.as_bytes()),
        serde_json::to_string(origin).expect("origin quotes")
    );
    if let Some((key, value)) = extra {
        client_data_json.push(',');
        client_data_json.push_str(&serde_json::to_string(key).expect("key quotes"));
        client_data_json.push(':');
        client_data_json.push_str(&value.to_string());
    }
    client_data_json.push('}');
    let client_data_json = client_data_json.into_bytes();

    let mut authenticator_data = Vec::new();
    authenticator_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    let flags = 0x01 | if extensions.is_some() { 0x80 } else { 0 };
    authenticator_data.push(flags);
    authenticator_data.extend_from_slice(&0u32.to_be_bytes());
    if let Some(entries) = extensions {
        let map = ciborium::value::Value::Map(
            entries
                .iter()
                .map(|(key, value)| {
                    (
                        ciborium::value::Value::Text(key.clone()),
                        ciborium::value::Value::Integer((*value).into()),
                    )
                })
                .collect(),
        );
        ciborium::ser::into_writer(&map, &mut authenticator_data).expect("extensions encode");
    }

    let mut message = authenticator_data.clone();
    message.extend_from_slice(&Sha256::digest(&client_data_json));
    let key = SigningKey::from_slice(&PASSKEY_SEED).expect("valid P-256 scalar");
    let signature: Signature = key.sign(&message);
    WebAuthnAssertion {
        credential_id: credential_id.to_vec(),
        authenticator_data,
        client_data_json,
        signature: signature.to_der().as_bytes().to_vec(),
    }
}

fn default_har(site: &Site) -> HarBuilder {
    default_har_with_sign_in(site, &site.sign_in_body())
}

fn default_har_with_sign_in(site: &Site, body: &[u8]) -> HarBuilder {
    HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in_body(site, body)
        .upload(site.body())
        .post_body(
            "https://looklab.test/api/passkey/register/start",
            br#"{"display_handle":"alice"}"#,
        )
        .post_body(
            "https://looklab.test/api/passkey/register/finish",
            br#"{"handle":"registration-handle","credential":{"id":"Y3JlZA","rawId":"Y3JlZA","type":"public-key","response":{"clientDataJSON":"e30","attestationObject":"oA"},"clientExtensionResults":{}}}"#,
        )
}

/// One send whose single session key covers every site's batch.
fn send_har(sites: &[&Site]) -> HarBuilder {
    let uploaded = (0..sites.len()).collect::<Vec<_>>();
    send_har_of(sites, &uploaded)
}

/// The manifest covers every site; only `uploaded` batches are in the HAR.
fn send_har_of(sites: &[&Site], uploaded: &[usize]) -> HarBuilder {
    let nonce = Nonce::from_bytes([0x42; 32]);
    let hashes = sites.iter().map(|site| site.hash()).collect::<Vec<_>>();
    let send = SendManifest::canonical(hashes).expect("send manifest");
    let first = sites[0];
    let signature = first.sign(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
    let mut har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(first);
    for &index in uploaded {
        har = har.upload(sites[index].body_with(&nonce, &send, &signature));
    }
    har
}

struct HarBuilder {
    entries: Vec<Value>,
    token: Option<String>,
}

impl HarBuilder {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            token: None,
        }
    }

    fn with_token(mut self, token: &str) -> Self {
        self.token = Some(token.to_owned());
        self
    }

    fn sign_in(self, site: &Site) -> Self {
        self.sign_in_body(site, &site.sign_in_body())
    }

    fn sign_in_body(mut self, site: &Site, body: &[u8]) -> Self {
        let mut value = entry(
            "POST",
            "https://looklab.test/api/session",
            Some(body),
            None,
            false,
        );
        value["request"]["postData"]["mimeType"] = json!("application/json");
        value["response"] = json!({
            "content": {
                "text": json!({
                    "status_token": site.token_string(),
                    "expires_at": 1_800_000_000_u64,
                    "roles": [],
                    "tier": "visitor",
                })
                .to_string(),
            }
        });
        self.entries.push(value);
        self.token = Some(site.token_string());
        self
    }

    fn get(mut self, url: &str) -> Self {
        self.entries.push(entry("GET", url, None, None, false));
        self
    }

    fn get_signed(mut self, url: &str) -> Self {
        self.entries
            .push(entry("GET", url, None, self.token.as_deref(), true));
        self
    }

    fn get_signed_at(mut self, url: &str, time: &str) -> Self {
        self.entries.push(entry_at(
            "GET",
            url,
            None,
            self.token.as_deref(),
            true,
            time,
        ));
        self
    }

    fn started_at(mut self, started: &str) -> Self {
        let Some(entry) = self.entries.last_mut() else {
            panic!("a start time needs a request");
        };
        entry["startedDateTime"] = json!(started);
        self
    }

    fn post(mut self, url: &str) -> Self {
        self.entries.push(entry("POST", url, None, None, false));
        self
    }

    fn post_body(mut self, url: &str, body: &[u8]) -> Self {
        self.entries
            .push(entry("POST", url, Some(body), None, false));
        self
    }

    fn post_auth(mut self, url: &str, body: &[u8]) -> Self {
        let mut value = entry("POST", url, Some(body), self.token.as_deref(), false);
        value["request"]["postData"]["mimeType"] = json!("application/json");
        self.entries.push(value);
        self
    }

    fn post_signed(mut self, url: &str) -> Self {
        self.entries
            .push(entry("POST", url, None, self.token.as_deref(), true));
        self
    }

    fn delete_signed(mut self, url: &str) -> Self {
        self.entries
            .push(entry("DELETE", url, None, self.token.as_deref(), true));
        self
    }

    fn upload(mut self, body: Vec<u8>) -> Self {
        self.entries.push(entry(
            "POST",
            "https://looklab.test/api/upload",
            Some(&body),
            self.token.as_deref(),
            false,
        ));
        self
    }

    fn response(mut self, status: i32, body: Value) -> Self {
        self.entries.last_mut().expect("request")["response"] = json!({
            "status": status,
            "content": { "text": body.to_string() },
        });
        self
    }

    fn confirmation(mut self, body: &[u8]) -> Self {
        let mut value = entry(
            "POST",
            "https://looklab.test/api/manual-confirmations",
            Some(body),
            self.token.as_deref(),
            false,
        );
        value["request"]["postData"]["mimeType"] = json!("application/json");
        self.entries.push(value);
        self
    }

    fn withdrawal(mut self, body: &[u8]) -> Self {
        let mut value = entry(
            "POST",
            "https://looklab.test/api/manual-confirmations/withdraw",
            Some(body),
            self.token.as_deref(),
            false,
        );
        value["request"]["postData"]["mimeType"] = json!("application/json");
        self.entries.push(value);
        self
    }

    fn manual_summary(mut self, camera: &str) -> Self {
        self.entries.push(entry(
            "GET",
            &format!("https://looklab.test/api/manual-confirmations/{camera}"),
            None,
            None,
            false,
        ));
        self
    }

    fn get_body(mut self, url: &str, body: &[u8]) -> Self {
        self.entries
            .push(entry("GET", url, Some(body), None, false));
        self
    }

    fn get_signed_body(mut self, url: &str, body: &[u8]) -> Self {
        self.entries
            .push(entry("GET", url, Some(body), self.token.as_deref(), true));
        self
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        let Some(last) = self.entries.last_mut() else {
            panic!("a header needs a request");
        };
        last["request"]["headers"]
            .as_array_mut()
            .expect("headers are an array")
            .push(json!({"name": name, "value": value}));
        self
    }

    fn without_header(mut self, name: &str) -> Self {
        let Some(last) = self.entries.last_mut() else {
            panic!("a header needs a request");
        };
        last["request"]["headers"]
            .as_array_mut()
            .expect("headers are an array")
            .retain(|header| {
                !header["name"]
                    .as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case(name))
            });
        self
    }

    fn without_authorization(self) -> Self {
        self.without_header("authorization")
    }

    fn json(&self) -> String {
        json!({
            "log": {
                "version": "1.2",
                "creator": {"name": "looklab-verify-payload-test", "version": "1"},
                "entries": self.entries,
            }
        })
        .to_string()
    }
}

fn header_domain(method: &str, path: &str) -> RequestDomain {
    match (method, path) {
        ("GET", "/api/session") => RequestDomain::SessionRead,
        ("GET", "/api/session/status") => RequestDomain::ContributionFeed,
        ("GET", path) if path.starts_with("/api/send-status/") => RequestDomain::SendStatus,
        ("DELETE", "/api/session") => RequestDomain::SessionRevokeOne,
        ("POST", "/api/session/revoke") => RequestDomain::SessionRevoke,
        ("GET", "/api/mod/queue") => RequestDomain::ModQueue,
        _ => RequestDomain::ModProposal,
    }
}

fn entry(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    token: Option<&str>,
    signature: bool,
) -> Value {
    entry_at(
        method,
        url,
        body,
        token,
        signature,
        &HEADER_TIME.to_string(),
    )
}

fn entry_at(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    token: Option<&str>,
    signature: bool,
    time: &str,
) -> Value {
    let mut headers = vec![
        json!({"name": "Host", "value": "looklab.test"}),
        json!({"name": "Accept", "value": "*/*"}),
        json!({"name": "Sec-Fetch-Site", "value": "same-origin"}),
    ];
    if let Some(token) = token {
        headers.push(json!({"name": "Authorization", "value": format!("Bearer {token}")}));
    }
    if signature {
        let path = url
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|index| &rest[index..]))
            .unwrap_or(url);
        let digest = request_digest(
            header_domain(method, path),
            &looklab_upload::bind(&[method.as_bytes(), path.as_bytes(), time.as_bytes()]),
        );
        let key = SigningKey::from_slice(&SESSION_SEED).expect("valid P-256 scalar");
        let signature: Signature = key.sign(digest.as_bytes());
        let value = SessionSignature::from_slice(&signature.to_bytes())
            .expect("64-byte ECDSA signature")
            .to_base64url();
        headers.push(json!({"name": "X-Looklab-Signature", "value": value}));
        headers.push(json!({"name": "X-Looklab-Time", "value": time}));
    }
    let mut request = json!({
        "method": method,
        "url": url,
        "headers": headers,
    });
    if let Some(body) = body {
        request["postData"] = json!({
            "mimeType": "application/octet-stream",
            "text": base64::engine::general_purpose::STANDARD.encode(body),
            "encoding": "base64",
        });
    }
    json!({
        "startedDateTime": "2025-10-09T08:53:20.000Z",
        "request": request,
    })
}

fn run(fixture: &Fixture, hars: &[&Path], state: &Path) -> (bool, String) {
    run_with(fixture, hars, state, &["--intent", "native"])
}

fn run_with(
    fixture: &Fixture,
    hars: &[&Path],
    state: &Path,
    intent_args: &[&str],
) -> (bool, String) {
    run_extra(fixture, hars, state, intent_args, &[])
}

fn run_extra(
    fixture: &Fixture,
    hars: &[&Path],
    state: &Path,
    intent_args: &[&str],
    extra: &[&str],
) -> (bool, String) {
    let files = std::iter::once(fixture.raw.as_path())
        .chain(fixture.jpegs.iter().map(PathBuf::as_path))
        .collect::<Vec<_>>();
    run_files(fixture, hars, state, intent_args, extra, &files)
}

fn run_files(
    fixture: &Fixture,
    hars: &[&Path],
    state: &Path,
    intent_args: &[&str],
    extra: &[&str],
    files: &[&Path],
) -> (bool, String) {
    let (status, output) = run_files_status(fixture, hars, state, intent_args, extra, files);
    (status == Some(0), output)
}

fn run_files_status(
    fixture: &Fixture,
    hars: &[&Path],
    state: &Path,
    intent_args: &[&str],
    extra: &[&str],
    files: &[&Path],
) -> (Option<i32>, String) {
    let mut command = Command::cargo_bin("looklab").expect("built binary");
    command
        .args(["verify-payload", "--seeds"])
        .arg(&fixture.seeds);
    for har in hars {
        command.arg("--har").arg(har);
    }
    command
        .arg("--module")
        .arg(&fixture.module)
        .args(["--origin", ORIGIN, "--rp-id", RP_ID, "--data"])
        .arg(&fixture.data)
        .args(["--kind", "library"])
        .args(intent_args)
        .args(extra)
        .arg("--state")
        .arg(state)
        .args([
            "--pow-memory-kib",
            "8",
            "--pow-iterations",
            "1",
            "--pow-difficulty",
            "0",
        ])
        .args(files);
    let output = command.output().expect("command runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code(), text)
}

fn run_minimal(fixture: &Fixture, har: &Path, state: &Path) -> (bool, String) {
    run_minimal_with_data(fixture, har, state, &fixture.data)
}

fn run_minimal_with_data(
    fixture: &Fixture,
    har: &Path,
    state: &Path,
    data: &Path,
) -> (bool, String) {
    let mut command = Command::cargo_bin("looklab").expect("built binary");
    command
        .args(["verify-payload", "--module"])
        .arg(&fixture.module)
        .args(["--origin", ORIGIN, "--rp-id", RP_ID, "--data"])
        .arg(data)
        .args(["--kind", "library", "--intent", "native"])
        .arg("--har")
        .arg(har)
        .arg("--state")
        .arg(state);
    let output = command.output().expect("command runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

fn har_path(name: &str, json: &str) -> PathBuf {
    let path = fixture().dir.join(format!("har-{name}.json"));
    std::fs::write(&path, json).expect("HAR writes");
    path
}

fn state_path(name: &str) -> PathBuf {
    let path = fixture().dir.join(format!("state-{name}.json"));
    let _ = std::fs::remove_file(&path);
    path
}

fn copy_dir(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).expect("target directory");
    for entry in std::fs::read_dir(source).expect("source directory") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if path.is_dir() {
            copy_dir(&path, &target.join(entry.file_name()));
        } else {
            std::fs::copy(&path, target.join(entry.file_name())).expect("file copy");
        }
    }
}

fn batch_manifest_start(body: &[u8]) -> usize {
    let send_len =
        u32::from_le_bytes(body[40..44].try_into().expect("send manifest length")) as usize;
    44 + send_len + 4
}

fn splice_manifest(body: &[u8], extra: &[u8]) -> Vec<u8> {
    let mut out = body.to_vec();
    let start = batch_manifest_start(&out);
    let len = u32::from_le_bytes(out[start - 4..start].try_into().expect("manifest length"));
    let len = len as usize;
    out.splice(start + len..start + len, extra.iter().copied());
    out[start - 4..start].copy_from_slice(&((len + extra.len()) as u32).to_le_bytes());
    out
}

/// Rebuilds a version-4 envelope, which a HAR recorded before the cutover carries.
fn v4_body(
    site: &Site,
    nonce: Nonce,
    send: &SendManifest,
    assertion: &WebAuthnAssertion,
) -> Vec<u8> {
    let send_bytes = canonical_send_manifest_bytes(send);
    let manifest_bytes = canonical_manifest_bytes(&site.manifest);
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION_V4.to_le_bytes());
    out.extend_from_slice(nonce.as_bytes());
    out.extend_from_slice(&(send_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&send_bytes);
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&manifest_bytes);
    out.push(assertion.credential_id.len() as u8);
    out.extend_from_slice(&assertion.credential_id);
    for part in [
        &assertion.authenticator_data,
        &assertion.client_data_json,
        &assertion.signature,
    ] {
        out.extend_from_slice(&(part.len() as u16).to_le_bytes());
        out.extend_from_slice(part);
    }
    let challenge = Challenge::new(&nonce, &manifest_hash(&site.manifest));
    let pow = solve(&challenge, site.manifest.images.len() as u32, &POW, 0)
        .expect("proof-of-work solves");
    out.push(POW_K as u8);
    for solution in pow.iter() {
        out.extend_from_slice(&solution.to_le_bytes());
    }
    match &site.serial {
        Some(serial) => RawSerial::from_envelope_ascii(serial)
            .expect("valid serial")
            .write_envelope_field(&mut out),
        None => out.push(0),
    }
    out.extend_from_slice(&(site.blobs.len() as u16).to_le_bytes());
    for blob in &site.blobs {
        out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        out.extend_from_slice(blob);
    }
    out
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn session_body(site: &Site, extra: Option<(&str, Value)>) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(&site.sign_in_body()).expect("sign-in body JSON");
    if let Some((key, extra)) = extra {
        value[key] = extra;
    }
    serde_json::to_vec(&value).expect("session body JSON")
}

fn session_body_with_digest(site: &Site, digest: [u8; 32]) -> Vec<u8> {
    let challenge = Challenge::new(&site.sign_in_nonce, &ManifestHash::from_bytes(digest));
    site.sign_in_body_with(challenge)
}

#[test]
fn reproduces_a_cropped_upload_and_passes() {
    let fixture = cropped_fixture();
    let site = Site::from_fixture(fixture);
    assert_upload_passes(fixture, &site, "cropped");
}

#[test]
fn priority_payload_reproduces_raw_conflict_and_rejects_wrong_mode() {
    let fixture = priority_fixture();
    let ordinary = Site::from_fixture(fixture);
    let priority = ordinary.clone().with_priority(fixture);
    assert_ne!(priority.hash(), ordinary.hash());
    let Some(PendingMode::DynamicRangePriority(evidence)) = &priority.pending_mode else {
        panic!("typed priority evidence")
    };
    assert!(evidence.iter().all(|raw| raw.selector == Some(1)
        && raw.auto_strength == Some(2)
        && raw.fixed_strength.is_none()));
    let bytes = priority.body();
    assert_eq!(&bytes[6..8], &VERSION_V6.to_le_bytes());
    assert_upload_passes(fixture, &priority, "priority-roundtrip");

    // An old recorded ordinary send is still audited as ordinary, not treated
    // as a lossless representation of the priority mode.
    let har = har_path("priority-legacy", &default_har(&ordinary).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("priority-legacy"));
    assert!(
        success && output.contains("legacy ordinary manifest"),
        "{output}"
    );

    let mut wrong = priority.clone();
    let Some(PendingMode::DynamicRangePriority(raw)) = wrong.pending_mode.as_mut() else {
        panic!("typed priority evidence")
    };
    for evidence in raw {
        evidence.auto_strength = Some(1);
    }
    let har = har_path("priority-wrong", &default_har(&wrong).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("priority-wrong"));
    assert!(
        !success && output.contains("DR Priority evidence does not match"),
        "{output}"
    );

    // A version-only downgrade must not cause the extension to be discarded.
    let mut downgraded = bytes;
    downgraded[6..8].copy_from_slice(&VERSION.to_le_bytes());
    let har = har_path(
        "priority-downgrade",
        &HarBuilder::new()
            .sign_in(&priority)
            .upload(downgraded)
            .json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("priority-downgrade"));
    assert!(
        !success && output.contains("not the canonical envelope"),
        "{output}"
    );
}

#[test]
fn mixed_version_send_reconciles_priority_receipt_and_retry() {
    use looklab_upload::SendState;
    let fixture = priority_fixture();
    let legacy = Site::from_fixture(fixture).only(&[1]);
    let priority = Site::from_fixture(fixture)
        .with_priority(fixture)
        .only(&[0]);
    let send = SendManifest::canonical(vec![priority.hash(), legacy.hash()]).unwrap();
    let nonce = priority.nonce;
    let signature = priority.sign(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
    let first = priority.body_with(&nonce, &send, &signature);
    let second = legacy.body_with(&nonce, &send, &signature);
    let har = HarBuilder::new()
        .sign_in(&priority)
        .upload(first.clone())
        .response(-1, Value::Null)
        .get_signed(&status_url(&nonce, &send))
        .response(
            200,
            json!(receipt_snapshot(
                &send,
                SendState::Open,
                Some(priority.hash())
            )),
        )
        .upload(first)
        .response(409, json!({"error":"SEND_REPLAYED"}))
        .upload(second)
        .response(
            201,
            json!({"contribution_id":"00000000-0000-4000-8000-000000000003"}),
        );
    let har = har_path("priority-mixed-retry", &har.json());
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("priority-mixed-retry"),
    );
    assert!(success, "{output}");
    assert!(
        output.contains("version-6 batch(es)") && output.contains("version-5 batch(es)"),
        "{output}"
    );
}

#[test]
fn reproduces_an_upload_and_passes() {
    let fixture = fixture();
    let site = Site::new();
    let har = har_path("pass", &default_har(&site).json());
    let state = state_path("pass");
    let (success, output) = run(fixture, &[har.as_path()], &state);

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
    assert!(output.contains("reproduced byte for byte"), "{output}");
    assert!(
        output.contains("reproduced and declared fields match"),
        "{output}"
    );
    assert!(
        output.contains("body: fujifilm/x-s10 (reproduced"),
        "{output}"
    );
    assert!(output.contains("firmware: 1.00 (reproduced"), "{output}");
    assert!(output.contains("sim: provia (reproduced"), "{output}");
    assert!(output.contains("kind: Library (declared)"), "{output}");
    assert!(output.contains("intent: native (declared)"), "{output}");
    assert!(output.contains("display_handle"), "{output}");
    assert!(output.contains("registration-handle"), "{output}");
    assert!(
        output.contains("Residual channels (documented, not closed):"),
        "{output}"
    );

    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(&state).expect("state file")).expect("json");
    assert_eq!(recorded["credentials"][0]["credential_id"], hex(CREDENTIAL));
}

#[test]
fn unresolved_payload_reproduces_only_without_a_settings_mapping() {
    let installed = fixture();
    let site = Site::new()
        .with_sim(looklab_upload::SimSelection::UNRESOLVED_WIRE)
        .with_settings(ControlSettings::new(Vec::new()).unwrap());
    let har = har_path("unresolved", &default_har(&site).json());

    let (success, output) = run(installed, &[&har], &state_path("unresolved-mapped"));
    assert!(!success, "{output}");
    assert!(
        output.contains("sim key is unresolved, reproduced provia"),
        "{output}"
    );

    let data = tempfile::tempdir().unwrap();
    let bodies = data.path().join("bodies");
    std::fs::create_dir(&bodies).unwrap();
    std::fs::copy(
        installed.data.join("bodies/fujifilm-x-s10.body.yaml"),
        bodies.join("fujifilm-x-s10.body.yaml"),
    )
    .unwrap();
    std::fs::write(
        bodies.join("fujifilm-x-s10.yaml"),
        "body: fujifilm/x-s10\nepochs: []\n",
    )
    .unwrap();
    let unresolved = Fixture {
        data: data.path().to_owned(),
        ..installed.clone()
    };
    let (success, output) = run(&unresolved, &[&har], &state_path("unresolved-unmapped"));
    assert!(success, "{output}");
    assert!(
        output.contains("reproduced and declared fields match, byte for byte"),
        "{output}"
    );
}

#[test]
fn the_file_order_within_a_group_does_not_change_the_reproduction() {
    let fixture = fixture();
    let site = Site::new();
    let har = har_path("file-order", &default_har(&site).json());
    let state = state_path("file-order");
    let files = std::iter::once(fixture.raw.as_path())
        .chain(fixture.jpegs.iter().rev().map(PathBuf::as_path))
        .collect::<Vec<_>>();
    let (success, output) = run_files(
        fixture,
        &[har.as_path()],
        &state,
        &["--intent", "native"],
        &[],
        &files,
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn multiple_native_batches_from_one_raw_verify() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let har = har_path("simulations", &send_har(&[&provia, &chrome]).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("simulations"));

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn a_mixed_colour_and_monochrome_group_verifies() {
    let fixture = monochrome_fixture();
    let colour = Site::from_fixture(fixture).only(&[0]);
    let monochrome = Site::from_fixture(fixture)
        .only(&[1])
        .with_monochrome("acros")
        .with_settings(derived_control_settings(fixture, 1));
    let har = har_path("mixed", &send_har(&[&colour, &monochrome]).json());
    let extra = monochrome_extra(fixture);
    let extra_refs = extra.iter().map(String::as_str).collect::<Vec<_>>();
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("mixed"),
        &["--intent", "native"],
        &extra_refs,
    );

    assert!(success, "{output}");
}

#[test]
fn a_monochrome_batch_without_authorization_fails() {
    let fixture = monochrome_fixture();
    let colour = Site::from_fixture(fixture).only(&[0]);
    let monochrome = Site::from_fixture(fixture)
        .only(&[1])
        .with_monochrome("acros")
        .with_settings(derived_control_settings(fixture, 1));
    let har = har_path(
        "mixed-unconsented",
        &send_har(&[&colour, &monochrome]).json(),
    );
    let extra = monochrome_extra(fixture);
    let declarations = extra[2..].iter().map(String::as_str).collect::<Vec<_>>();
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("mixed-unconsented"),
        &["--intent", "native"],
        &declarations,
    );

    assert!(!success, "{output}");
}

#[test]
fn a_colour_label_on_a_bw_batch_fails() {
    let fixture = monochrome_fixture();
    let colour = Site::from_fixture(fixture).only(&[0]);
    let mislabelled = Site::from_fixture(fixture)
        .only(&[1])
        .with_sim("acros")
        .with_settings(derived_control_settings(fixture, 1));
    let har = har_path("mislabelled-bw", &send_har(&[&colour, &mislabelled]).json());
    let extra = monochrome_extra(fixture);
    let extra_refs = extra.iter().map(String::as_str).collect::<Vec<_>>();
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("mislabelled-bw"),
        &["--intent", "native"],
        &extra_refs,
    );

    assert!(!success, "{output}");
}

#[test]
fn one_send_split_across_hars_verifies() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let first = har_path("split-a", &send_har_of(&[&provia, &chrome], &[0]).json());
    let second = har_path("split-b", &send_har_of(&[&provia, &chrome], &[1]).json());
    let (success, output) = run(
        fixture,
        &[first.as_path(), second.as_path()],
        &state_path("split-across-hars"),
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn conflicting_send_manifests_across_hars_fail() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let first = har_path("conflict-a", &default_har(&provia).json());
    let second = har_path("conflict-b", &default_har(&chrome).json());
    let (success, output) = run(
        fixture,
        &[first.as_path(), second.as_path()],
        &state_path("conflicting-sends"),
    );

    assert!(!success, "{output}");
}

#[test]
fn each_render_verifies_its_own_firmware() {
    let fixture = render_firmware_fixture();
    let raw_version = Site::from_fixture(fixture).only(&[0]);
    let render_version = Site::from_fixture(fixture).only(&[1]).with_firmware("1.10");
    let har = har_path(
        "render-firmware",
        &send_har(&[&raw_version, &render_version]).json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("render-firmware"));

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn a_matching_declare_setting_passes() {
    let fixture = declared_fixture();
    let site = Site::from_fixture(fixture).with_declared_color_chrome_effect(2);
    let har = har_path("declared-pass", &default_har(&site).json());
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("declared-pass"),
        &["--intent", "native"],
        &["--declare-setting", "color_chrome_effect=2"],
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn a_missing_declare_setting_fails() {
    let fixture = declared_fixture();
    let site = Site::from_fixture(fixture).with_declared_color_chrome_effect(2);
    let control = har_path("declared-missing-control", &default_har(&site).json());
    let (success, output) = run_extra(
        fixture,
        &[control.as_path()],
        &state_path("declared-missing-control"),
        &["--intent", "native"],
        &["--declare-setting", "color_chrome_effect=2"],
    );
    assert!(success, "the control upload does not verify: {output}");

    let har = har_path("declared-missing", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("declared-missing"));

    assert!(!success, "{output}");
}

#[test]
fn a_different_declare_setting_fails() {
    let fixture = declared_fixture();
    let site = Site::from_fixture(fixture).with_declared_color_chrome_effect(2);
    let control = har_path("declared-wrong-control", &default_har(&site).json());
    let (success, output) = run_extra(
        fixture,
        &[control.as_path()],
        &state_path("declared-wrong-control"),
        &["--intent", "native"],
        &["--declare-setting", "color_chrome_effect=2"],
    );
    assert!(success, "the control upload does not verify: {output}");

    let har = har_path("declared-wrong", &default_har(&site).json());
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("declared-wrong"),
        &["--intent", "native"],
        &["--declare-setting", "color_chrome_effect=1"],
    );

    assert!(!success, "{output}");
}

#[test]
fn fails_on_a_fabricated_batch_field() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "firmware");

    let site = Site::new().with_firmware("1.01");
    let har = har_path("firmware", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("firmware"));

    assert!(!success, "{output}");
}

#[test]
fn reproduces_a_tagged_card_upload_and_passes() {
    let fixture = card_fixture();
    assert!(
        fixture
            .images
            .iter()
            .all(|image| image.metadata.render_tag.is_some()),
        "the fixture JPEGs carry render tags"
    );
    let tag = parse_render_tag(CARD_TAG).expect("render tag");
    let site = Site::from_fixture(fixture).with_intent(Intent::Card(CardDeclaration::tagged(tag)));
    let har = har_path("card-tagged", &default_har(&site).json());
    let (success, output) = run_with(
        fixture,
        &[har.as_path()],
        &state_path("card-tagged"),
        &["--intent", "card"],
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn reproduces_a_monochrome_card_upload_and_passes() {
    let fixture = mono_card_fixture();
    let tag = parse_render_tag(MONO_CARD_TAG).expect("render tag");
    let site = Site::from_fixture(fixture)
        .with_intent(Intent::Card(CardDeclaration::tagged(tag)))
        .with_monochrome("provia")
        .with_settings(derived_card_settings(fixture, 0, "acros"));
    let har = har_path("card-mono", &default_har(&site).json());
    let extra = card_extra(fixture, "acros");
    let extra_refs = extra.iter().map(String::as_str).collect::<Vec<_>>();
    let (success, output) = run_extra(
        fixture,
        &[har.as_path()],
        &state_path("card-mono"),
        &["--intent", "card"],
        &extra_refs,
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn fails_on_a_fabricated_render_tag() {
    let fixture = card_fixture();
    let tag = parse_render_tag(CARD_TAG).expect("render tag");
    let control =
        Site::from_fixture(fixture).with_intent(Intent::Card(CardDeclaration::tagged(tag.clone())));
    let control_har = har_path("card-fabricated-control", &default_har(&control).json());
    let (success, output) = run_with(
        fixture,
        &[control_har.as_path()],
        &state_path("card-fabricated-control"),
        &["--intent", "card"],
    );
    assert!(success, "the control upload does not verify: {output}");

    let mut forged = tag;
    forged.cid_prefix[0] ^= 0xff;
    let site =
        Site::from_fixture(fixture).with_intent(Intent::Card(CardDeclaration::tagged(forged)));
    let har = har_path("card-fabricated", &default_har(&site).json());
    let (success, output) = run_with(
        fixture,
        &[har.as_path()],
        &state_path("card-fabricated"),
        &["--intent", "card"],
    );

    assert!(!success, "{output}");
}

#[test]
fn accepts_a_user_declared_card_with_matching_firmware() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture).with_intent(user_declared_card("acme-sim", "2.0.1"));
    let har = har_path("card-declared", &default_har(&site).json());
    let (success, output) = run_with(
        fixture,
        &[har.as_path()],
        &state_path("card-declared"),
        &["--intent", "card", "--firmware", "acme-sim/2.0.1"],
    );

    assert!(success, "{output}");
    assert!(output.contains("PASS"), "{output}");
}

#[test]
fn fails_on_a_user_declared_card_firmware_mismatch() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture).with_intent(user_declared_card("acme-sim", "2.0.1"));
    let control = har_path("card-mismatch-control", &default_har(&site).json());
    let (success, output) = run_with(
        fixture,
        &[control.as_path()],
        &state_path("card-mismatch-control"),
        &["--intent", "card", "--firmware", "acme-sim/2.0.1"],
    );
    assert!(success, "the control upload does not verify: {output}");

    let har = har_path("card-mismatch", &default_har(&site).json());
    let (success, output) = run_with(
        fixture,
        &[har.as_path()],
        &state_path("card-mismatch"),
        &["--intent", "card", "--firmware", "acme-sim/9.9.9"],
    );

    assert!(!success, "{output}");
}

fn user_declared_card(firmware: &str, version: &str) -> Intent {
    Intent::Card(CardDeclaration::user_declared(
        FirmwareId::new(firmware).expect("firmware id"),
        FirmwareVersion::new(version).expect("firmware version"),
    ))
}

#[test]
fn fails_on_a_setting_outside_the_schema() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "hidden-setting");

    let site = Site::new().with_hidden_setting();
    let har = har_path("hidden-setting", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("hidden-setting"));

    assert!(!success, "{output}");
}

#[test]
fn fails_on_signed_zero_manifest_bytes() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "signed-zero");

    let site = Site::new().with_positive_zero_tone();
    let har = har_path("signed-zero", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("signed-zero"));

    assert!(!success, "{output}");
}

#[test]
fn fails_on_an_unrelated_serial() {
    let fixture = fixture();
    let site = Site::new().with_serial(b"SERIAL999");
    let har = har_path("serial", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("serial"));

    assert!(!success, "{output}");
    assert!(
        output.contains("matches no input file's EXIF serial"),
        "{output}"
    );
}

#[test]
fn fails_on_an_extra_manifest_field() {
    let fixture = fixture();
    let site = Site::new();
    let mut har = default_har(&site);
    let token = site.token_string();
    har.entries[2] = entry(
        "POST",
        "https://looklab.test/api/upload",
        Some(&splice_manifest(&site.body(), b"\x00")),
        Some(&token),
        false,
    );
    let har = har_path("extra-field", &har.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("extra-field"));

    assert!(!success, "{output}");
    assert!(output.contains("FAIL"), "{output}");
    assert!(output.contains("manifest"), "{output}");
}

#[test]
fn fails_on_a_reordered_field() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "reordered");

    let site = Site::new().reversed();
    let har = har_path("reordered", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("reordered"));

    assert!(!success, "{output}");
}

#[test]
fn fails_on_altered_samples_with_a_matching_manifest_hash() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "altered-samples");

    let mut site = Site::new();
    let samples = looklab_samples::decode(&site.blobs[0]).expect("the samples decode");
    let mut out_rgb = samples.out_rgb().to_vec();
    out_rgb[0][0] = if out_rgb[0][0] == 0.0 {
        0.5
    } else {
        out_rgb[0][0] / 2.0
    };
    let altered = looklab_samples::SampleSet::new(
        samples.header().clone(),
        samples.in_rgb().to_vec(),
        out_rgb,
        samples.density_w().to_vec(),
        samples.flags().to_vec(),
    )
    .expect("the altered samples validate");
    site.blobs[0] = looklab_samples::encode(&altered).expect("the altered samples encode");
    site.manifest.images[0].blob_sha256 = sha256(&site.blobs[0]);
    let har = har_path("altered-samples", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("altered-samples"));

    assert!(!success, "{output}");
}

#[test]
fn fails_on_a_batch_declaring_another_render_of_the_same_raw() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let control = har_path("mislabelled-control", &send_har(&[&provia, &chrome]).json());
    let (success, output) = run(
        fixture,
        &[control.as_path()],
        &state_path("mislabelled-control"),
    );
    assert!(success, "the control upload does not verify: {output}");

    let mislabelled = Site::from_fixture(fixture)
        .only(&[0])
        .with_sim("classic_chrome");
    let har = har_path("mislabelled", &send_har(&[&provia, &mislabelled]).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mislabelled"));

    assert!(!success, "{output}");
}

#[test]
fn fails_when_the_send_manifest_lists_a_batch_the_har_lacks() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let har = har_path(
        "missing-batch",
        &send_har_of(&[&provia, &chrome], &[0]).json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("missing-batch"));

    assert!(!success, "{output}");
    assert!(output.contains("missing from the HAR"), "{output}");
}

#[test]
fn fails_when_a_batch_is_uploaded_twice() {
    let fixture = fixture();
    let site = Site::new();
    let body = site.body();
    let har = har_path(
        "extra-batch",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .upload(body.clone())
            .upload(body)
            .json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("extra-batch"));

    assert!(!success, "{output}");
    assert!(output.contains("more than once"), "{output}");
}

fn receipt_snapshot(
    send: &SendManifest,
    state: looklab_upload::SendState,
    received: Option<looklab_upload::ManifestHash>,
) -> looklab_upload::SendStatus {
    looklab_upload::SendStatus {
        credential_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        state,
        expires_in_seconds: if state == looklab_upload::SendState::Open {
            120
        } else {
            0
        },
        batches: send
            .batches
            .iter()
            .map(|hash| looklab_upload::SendBatchStatus {
                hash: *hash,
                receipt: (*hash
                    == received.unwrap_or(looklab_upload::ManifestHash::from_bytes([0; 32])))
                .then(|| looklab_upload::SendBatchReceipt {
                    contribution_id: "00000000-0000-4000-8000-000000000002".to_owned(),
                    received_at: 1_700_000_000,
                }),
            })
            .collect(),
        attestations: Vec::new(),
    }
}

fn status_url(nonce: &Nonce, manifest: &SendManifest) -> String {
    format!(
        "https://looklab.test/api/send-status/{nonce:?}/{:?}",
        send_manifest_hash(manifest)
    )
}

#[test]
fn send_status_read_is_signed_and_canonical() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let send = SendManifest::canonical(vec![manifest_hash(&site.manifest)]).unwrap();
    let url = status_url(&site.nonce, &send);
    let mut initial = receipt_snapshot(&send, looklab_upload::SendState::Open, None);
    initial.batches.clear();
    let control = HarBuilder::new()
        .sign_in(&site)
        .get_signed(&url)
        .response(200, json!(initial))
        .upload(site.body());
    let har = har_path("status-signed", &control.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("status-signed"));
    assert!(success, "{output}");
    for (name, builder) in [
        (
            "status-query",
            HarBuilder::new()
                .sign_in(&site)
                .get_signed(&format!("{url}?q=1"))
                .upload(site.body()),
        ),
        (
            "status-malformed",
            HarBuilder::new()
                .sign_in(&site)
                .get_signed(&format!("{url}/extra"))
                .upload(site.body()),
        ),
        (
            "status-missing-signature",
            HarBuilder::new()
                .sign_in(&site)
                .get_signed(&url)
                .without_header("x-looklab-signature")
                .upload(site.body()),
        ),
    ] {
        let har = har_path(name, &builder.json());
        let (success, output) = run(fixture, &[har.as_path()], &state_path(name));
        assert!(!success, "{name}: {output}");
    }
}

#[test]
fn send_status_explains_ambiguous_retry_and_partial_resume() {
    use looklab_upload::SendState;
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let send = SendManifest::canonical(vec![
        manifest_hash(&provia.manifest),
        manifest_hash(&chrome.manifest),
    ])
    .unwrap();
    let nonce = provia.nonce;
    let signature = provia.sign(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
    let first = provia.body_with(&nonce, &send, &signature);
    let second = chrome.body_with(&nonce, &send, &signature);
    let url = status_url(&nonce, &send);
    let receipt = json!({"contribution_id": "00000000-0000-4000-8000-000000000003"});
    let retry = HarBuilder::new()
        .sign_in(&provia)
        .upload(first.clone())
        .response(-1, Value::Null)
        .get_signed(&url)
        .response(
            200,
            json!(receipt_snapshot(
                &send,
                SendState::Open,
                Some(manifest_hash(&provia.manifest))
            )),
        )
        .upload(first.clone())
        .response(409, json!({"error":"SEND_REPLAYED"}))
        .upload(second.clone())
        .response(201, receipt.clone());
    let har = har_path("status-retry", &retry.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("status-retry"));
    assert!(success, "{output}");

    let next_nonce = Nonce::from_bytes([0x99; 32]);
    let next_send = SendManifest::canonical(vec![manifest_hash(&chrome.manifest)]).unwrap();
    let next_sig = chrome.sign(&Challenge::for_send(
        &next_nonce,
        &send_manifest_hash(&next_send),
    ));
    let remainder = chrome.body_with(&next_nonce, &next_send, &next_sig);
    for (name, response_status, state, expected) in [
        ("status-terminal-resume", 200, SendState::Terminal, true),
        ("status-open-resume", 200, SendState::Open, false),
        ("status-withdrawn-resume", 200, SendState::Withdrawn, false),
        ("status-aborted-resume", -1, SendState::Terminal, false),
    ] {
        let har = HarBuilder::new()
            .sign_in(&provia)
            .upload(first.clone())
            .upload(second.clone())
            .response(400, json!({"error":"SEND_EXPIRED"}))
            .get_signed(&url)
            .response(
                response_status,
                json!(receipt_snapshot(
                    &send,
                    state,
                    Some(manifest_hash(&provia.manifest))
                )),
            )
            .upload(remainder.clone())
            .response(201, receipt.clone());
        let har = har_path(name, &har.json());
        let (success, output) = run(fixture, &[har.as_path()], &state_path(name));
        assert_eq!(success, expected, "{name}: {output}");
    }
}

#[test]
fn verified_payload_with_definitively_rejected_batch_has_partial_exit_status() {
    use looklab_upload::SendState;
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let first_hash = manifest_hash(&provia.manifest);
    let second_hash = manifest_hash(&chrome.manifest);
    let send = SendManifest::canonical(vec![first_hash, second_hash]).unwrap();
    let nonce = provia.nonce;
    let signature = provia.sign(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
    let first = provia.body_with(&nonce, &send, &signature);
    let second = chrome.body_with(&nonce, &send, &signature);
    let url = status_url(&nonce, &send);
    let rejection = json!({"error":"SCHEMA_INVALID","reason":"SPATIAL_NOT_TOLERATED"});
    let first_receipt = json!({"contribution_id":"00000000-0000-4000-8000-000000000002"});
    let terminal = receipt_snapshot(&send, SendState::Terminal, Some(first_hash));
    let build = || {
        HarBuilder::new()
            .sign_in(&provia)
            .upload(first.clone())
            .response(201, first_receipt.clone())
    };
    let rejected = || {
        build()
            .upload(second.clone())
            .response(400, rejection.clone())
    };
    let files = std::iter::once(fixture.raw.as_path())
        .chain(fixture.jpegs.iter().map(PathBuf::as_path))
        .collect::<Vec<_>>();
    let check = |name: &str, builder: HarBuilder, expected: i32| {
        let har = har_path(name, &builder.json());
        let (status, output) = run_files_status(
            fixture,
            &[har.as_path()],
            &state_path(name),
            &["--intent", "native"],
            &[],
            &files,
        );
        assert_eq!(status, Some(expected), "{name}: {output}");
        if expected == 2 {
            assert!(output.contains("Payload: verified"), "{output}");
            assert!(
                output.contains("Delivery: partial — 1 received, 1 definitively rejected"),
                "{output}"
            );
        } else {
            assert!(!output.contains("Delivery: partial"), "{output}");
            if expected == 0 {
                assert!(output.contains("\nPASS"), "{output}");
            }
        }
    };
    let terminal_proof =
        |builder: HarBuilder| builder.get_signed(&url).response(200, json!(terminal));
    check("definitive-terminal-partial", terminal_proof(rejected()), 2);
    check(
        "definitive-open-unverified",
        rejected().get_signed(&url).response(
            200,
            json!(receipt_snapshot(&send, SendState::Open, Some(first_hash))),
        ),
        1,
    );
    check(
        "definitive-unknown-error",
        terminal_proof(
            build()
                .upload(second.clone())
                .response(400, json!({"error":"POW_INVALID"})),
        ),
        1,
    );
    check(
        "definitive-transport-unknown",
        terminal_proof(build().upload(second.clone()).response(-1, Value::Null)),
        1,
    );
    check("definitive-unattempted", terminal_proof(build()), 1);
    check(
        "definitive-duplicate",
        terminal_proof(
            rejected()
                .upload(second.clone())
                .response(400, rejection.clone()),
        ),
        1,
    );
    let mut contradiction = terminal.clone();
    contradiction
        .batches
        .iter_mut()
        .find(|item| item.hash == second_hash)
        .unwrap()
        .receipt = Some(looklab_upload::SendBatchReceipt {
        contribution_id: "00000000-0000-4000-8000-000000000003".to_owned(),
        received_at: 1_700_000_000,
    });
    check(
        "definitive-contradicted-receipt",
        rejected()
            .get_signed(&url)
            .response(200, json!(contradiction)),
        1,
    );
    let next_nonce = Nonce::from_bytes([0x99; 32]);
    let next_send = SendManifest::canonical(vec![second_hash]).unwrap();
    let next_sig = chrome.sign(&Challenge::for_send(
        &next_nonce,
        &send_manifest_hash(&next_send),
    ));
    check(
        "definitive-later-unique-receipt",
        terminal_proof(rejected())
            .upload(chrome.body_with(&next_nonce, &next_send, &next_sig))
            .response(
                201,
                json!({"contribution_id":"00000000-0000-4000-8000-000000000003"}),
            ),
        0,
    );
}

#[test]
fn a_resumed_send_can_be_resigned_by_the_same_credential() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let nonce = provia.nonce;
    let send = SendManifest::canonical(vec![
        manifest_hash(&provia.manifest),
        manifest_hash(&chrome.manifest),
    ])
    .unwrap();
    let challenge = Challenge::for_send(&nonce, &send_manifest_hash(&send));
    let mut resumed = chrome
        .clone()
        .with_session_seed(OTHER_SESSION_SEED)
        .with_certified_seed(OTHER_SESSION_SEED);
    resumed.token = [23; 32];
    resumed.sign_in_nonce = Nonce::from_bytes([24; 32]);
    let har = HarBuilder::new()
        .sign_in(&provia)
        .upload(provia.body_with(&nonce, &send, &provia.sign(&challenge)))
        .sign_in(&resumed)
        .upload(resumed.body_with(&nonce, &send, &resumed.sign(&challenge)));
    let har = har_path("resigned-send", &har.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("resigned-send"));
    assert!(success, "{output}");
}

#[test]
fn fails_when_a_batch_is_not_in_the_send_manifest() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let mut bytes = provia.body();
    let wrong = SendManifest::canonical(vec![manifest_hash(&chrome.manifest)]).expect("send");
    let send_len =
        u32::from_le_bytes(bytes[40..44].try_into().expect("send manifest length")) as usize;
    let replacement = looklab_upload::canonical_send_manifest_bytes(&wrong);
    assert_eq!(replacement.len(), send_len, "one-batch send manifests");
    bytes[44..44 + send_len].copy_from_slice(&replacement);
    let har = har_path(
        "not-in-manifest",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&provia)
            .upload(bytes)
            .json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("not-in-manifest"));

    assert!(!success, "{output}");
    assert!(
        output.contains("not listed in the send manifest"),
        "{output}"
    );
}

#[test]
fn fails_when_a_batch_is_signed_by_another_credential() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let nonce = Nonce::from_bytes([0x42; 32]);
    let send = SendManifest::canonical(vec![
        manifest_hash(&provia.manifest),
        manifest_hash(&chrome.manifest),
    ])
    .expect("send");
    let challenge = Challenge::for_send(&nonce, &send_manifest_hash(&send));
    let first = provia.sign(&challenge);
    let other = chrome
        .clone()
        .with_session_seed(OTHER_SESSION_SEED)
        .sign(&challenge);
    let har = har_path(
        "another-credential",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&provia)
            .upload(provia.body_with(&nonce, &send, &first))
            .upload(chrome.body_with(&nonce, &send, &other))
            .json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("another-credential"));

    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_when_a_sends_batches_carry_different_session_signatures() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let nonce = Nonce::from_bytes([0x42; 32]);
    let send = SendManifest::canonical(vec![
        manifest_hash(&provia.manifest),
        manifest_hash(&chrome.manifest),
    ])
    .expect("send");
    let challenge = Challenge::for_send(&nonce, &send_manifest_hash(&send));
    let first = provia.sign(&challenge);
    let second = chrome
        .clone()
        .with_session_seed(OTHER_SESSION_SEED)
        .sign(&challenge);
    assert_ne!(first, second, "the two batches carry different bytes");
    let har = har_path(
        "different-signatures",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&provia)
            .upload(provia.body_with(&nonce, &send, &first))
            .upload(chrome.body_with(&nonce, &send, &second))
            .json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("different-signatures"),
    );
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_when_a_confirmation_carries_a_different_session_signature() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let confirmation = manual_confirmation(fixture);
    let (send, signature) = confirmation_send(&site, &confirmation);
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&send));
    let other = site
        .clone()
        .with_session_seed(OTHER_SESSION_SEED)
        .sign(&challenge);
    assert_ne!(signature, other, "the confirmation carries different bytes");
    let body = confirmation_body(&site.nonce, &send, &other, &confirmation);
    let har = har_path(
        "confirmation-different-signature",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .upload(site.body_with(&site.nonce, &send, &signature))
            .confirmation(&body)
            .json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("confirmation-different-signature"),
    );
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_when_a_send_mixes_nonces() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let first_nonce = Nonce::from_bytes([0x42; 32]);
    let second_nonce = Nonce::from_bytes([0x43; 32]);
    let send = SendManifest::canonical(vec![
        manifest_hash(&provia.manifest),
        manifest_hash(&chrome.manifest),
    ])
    .expect("send");
    let first_signature = provia.sign(&Challenge::for_send(
        &first_nonce,
        &send_manifest_hash(&send),
    ));
    let second_signature = provia.sign(&Challenge::for_send(
        &second_nonce,
        &send_manifest_hash(&send),
    ));
    let har = har_path(
        "mixed-nonce",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&provia)
            .upload(provia.body_with(&first_nonce, &send, &first_signature))
            .upload(chrome.body_with(&second_nonce, &send, &second_signature))
            .json(),
    );
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mixed-nonce"));

    assert!(!success, "{output}");
    assert!(output.contains("missing from the HAR"), "{output}");
}

#[test]
fn fails_on_the_same_image_twice_in_one_upload() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "repeated-image");

    let mut site = Site::new();
    let image = site.manifest.images[0].clone();
    let blob = site.blobs[0].clone();
    site.manifest.images.push(image);
    site.blobs.push(blob);
    let har = har_path("repeated-image", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("repeated-image"));

    assert!(!success, "{output}");
}

#[test]
fn a_har_that_omits_a_prepared_image_fails() {
    let fixture = fixture();
    assert_upload_passes(fixture, &Site::new(), "omitted-image");

    let site = Site::new().only(&[0]);
    let har = har_path("omitted-image", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("omitted-image"));

    assert!(!success, "{output}");
}

#[test]
fn fails_on_trailing_bytes() {
    let fixture = fixture();
    let site = Site::new();
    let mut body = site.body();
    body.push(0);
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(&site)
        .upload(body)
        .json();
    let har = har_path("trailing", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("trailing"));

    assert!(!success, "{output}");
    assert!(output.contains("unexpected bytes"), "{output}");
}

#[test]
fn fails_on_altered_low_order_sample_bits() {
    let fixture = fixture();
    let site = Site::new();
    let mut body = site.body();
    let last = body.len() - 1;
    body[last] ^= 0x01;
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(&site)
        .upload(body)
        .json();
    let har = har_path("bits", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("bits"));

    assert!(!success, "{output}");
    assert!(output.contains("does not hash"), "{output}");
}

#[test]
fn fails_on_an_unexpected_request() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .get("https://looklab.test/collect?d=1")
        .json();
    let har = har_path("unexpected", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("unexpected"));

    assert!(!success, "{output}");
    assert!(output.contains("unexpected request"), "{output}");
    assert!(output.contains("/collect?d=1"), "{output}");
}

#[test]
fn accepts_a_passkey_session_request() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site).json();
    let har = har_path("session", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("session"));

    assert!(success, "{output}");
    assert!(
        output.contains("[expected] POST https://looklab.test/api/session"),
        "{output}"
    );
    assert!(
        output.contains(
            "H(nonce ‖ H(looklab-request-v1:session:) ‖ session public key) matches client_data_json"
        ),
        "{output}"
    );
}

#[test]
fn fails_on_a_session_body_with_an_extra_field() {
    let fixture = fixture();
    let site = Site::new();
    let body = session_body(&site, Some(("hidden", json!(1))));
    let har = default_har_with_sign_in(&site, &body).json();
    let har = har_path("session-extra", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("session-extra"));

    assert!(!success, "{output}");
    assert!(output.contains("unaccounted key \"hidden\""), "{output}");
}

#[test]
fn fails_on_a_session_challenge_over_another_payload() {
    let fixture = fixture();
    let site = Site::new();
    let body = session_body_with_digest(&site, sha256(b"looklab-request-v1:mod-session:"));
    let har = default_har_with_sign_in(&site, &body).json();
    let har = har_path("session-digest", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("session-digest"));

    assert!(!success, "{output}");
    assert!(output.contains("challenge"), "{output}");
}

#[test]
fn session_restore_requires_the_session_token_and_header_signature() {
    let fixture = fixture();
    let site = Site::new();
    let url = "https://looklab.test/api/session";
    let other = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(OTHER_SESSION_TOKEN);
    for (name, har, expected) in [
        ("valid", default_har(&site).get_signed(url), None),
        (
            "mismatch",
            default_har(&site).with_token(&other).get_signed(url),
            Some("other than the one recorded at sign-in"),
        ),
        (
            "invalid",
            default_har(&site)
                .get_signed(url)
                .without_header("authorization")
                .header("Authorization", "Bearer payload"),
            Some("not 43 base64url characters"),
        ),
        (
            "unsigned",
            default_har(&site)
                .get_signed(url)
                .without_header("x-looklab-signature"),
            Some("no X-Looklab-Signature"),
        ),
        (
            "query",
            default_har(&site).get_signed("https://looklab.test/api/session?payload=secret"),
            Some("unexpected request"),
        ),
        (
            "body",
            default_har(&site).get_signed_body(url, b"payload"),
            Some("carries a body"),
        ),
    ] {
        let har = har_path(&format!("restore-{name}"), &har.json());
        let (success, output) = run(
            fixture,
            &[har.as_path()],
            &state_path(&format!("restore-{name}")),
        );
        assert_eq!(success, expected.is_none(), "{name}: {output}");
        if let Some(finding) = expected {
            assert!(output.contains(finding), "{name}: {output}");
        }
    }
}

#[test]
fn fails_on_payload_bytes_in_a_session_body() {
    let fixture = fixture();
    let site = Site::new();
    let body = session_body(
        &site,
        Some((
            "payload",
            json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(site.body())),
        )),
    );
    let har = default_har_with_sign_in(&site, &body).json();
    let har = har_path("session-payload", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("session-payload"));
    assert!(!success, "{output}");
    assert!(output.contains("unaccounted key \"payload\""), "{output}");
}

#[test]
fn fails_on_payload_bytes_inside_registration_credentials() {
    let fixture = fixture();
    let site = Site::new();
    let body = serde_json::to_vec(&json!({
        "handle": "registration-handle",
        "credential": {
            "id": "Y3JlZA", "rawId": "Y3JlZA", "type": "public-key",
            "response": {"clientDataJSON": "e30", "attestationObject": "oA", "payload": [1, 2, 3]},
            "clientExtensionResults": {}
        }
    }))
    .expect("registration JSON");
    let har = default_har(&site)
        .post_body("https://looklab.test/api/passkey/register/finish", &body)
        .json();
    let har = har_path("registration-payload", &har);
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("registration-payload"),
    );
    assert!(!success, "{output}");
    assert!(
        output.contains("registration response carries an unaccounted key \"payload\""),
        "{output}"
    );
}

#[test]
fn fails_on_a_body_in_a_nonce_request() {
    let fixture = fixture();
    let site = Site::new();
    let har = HarBuilder::new()
        .post_body("https://looklab.test/api/nonce", b"{\"hidden\":1}")
        .sign_in(&site)
        .upload(site.body())
        .json();
    let har = har_path("nonce-body", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("nonce-body"));

    assert!(!success, "{output}");
    assert!(output.contains("carries a body"), "{output}");
    assert!(output.contains("hidden"), "{output}");
}

#[test]
fn marks_a_custom_header_for_review() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site).header("X-Secret", "hidden-value").json();
    let har = har_path("header", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("header"));

    assert!(success, "{output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains("X-Secret"), "{output}");
    assert!(output.contains("hidden-value"), "{output}");
}

#[test]
fn fails_on_a_wrong_challenge() {
    let fixture = fixture();
    let site = Site::new().with_challenge(Challenge::from_bytes([0x11; 32]));
    let har = har_path("challenge", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("challenge"));

    assert!(!success, "{output}");
    assert!(output.contains("challenge"), "{output}");
}

#[test]
fn fails_on_a_wrong_origin() {
    let fixture = fixture();
    let site = Site::new().with_origin("https://evil.test");
    let har = har_path("origin", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("origin"));

    assert!(!success, "{output}");
    assert!(output.contains("origin"), "{output}");
}

#[test]
fn fails_on_a_wrong_rp_id_hash() {
    let fixture = fixture();
    let site = Site::new().with_rp_id("other.test");
    let har = har_path("rp-id", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("rp-id"));

    assert!(!success, "{output}");
    assert!(output.contains("rpIdHash"), "{output}");
}

#[test]
fn two_sends_with_one_credential_verify_and_a_changed_credential_fails() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let second_nonce = Nonce::from_bytes([0x43; 32]);
    let first = har_path("credential-a", &default_har(&provia).json());
    let second = har_path(
        "credential-b",
        &default_har(&chrome.clone().with_nonce(second_nonce)).json(),
    );
    let (success, output) = run(
        fixture,
        &[first.as_path(), second.as_path()],
        &state_path("credential-control"),
    );
    assert!(success, "{output}");

    let changed = har_path(
        "credential-changed",
        &default_har(
            &chrome
                .with_nonce(second_nonce)
                .with_credential(OTHER_CREDENTIAL),
        )
        .json(),
    );
    let (success, output) = run(
        fixture,
        &[first.as_path(), changed.as_path()],
        &state_path("credential-changed"),
    );
    assert!(!success, "{output}");
}

#[test]
fn fails_when_the_credential_id_changes_between_runs() {
    let fixture = fixture();
    let state = state_path("credential-runs");
    let first = har_path("run-a", &default_har(&Site::new()).json());
    let (success, output) = run(fixture, &[first.as_path()], &state);
    assert!(success, "{output}");

    let second = har_path(
        "run-b",
        &default_har(&Site::new().with_credential(OTHER_CREDENTIAL)).json(),
    );
    let (success, output) = run(fixture, &[second.as_path()], &state);
    assert!(!success, "{output}");
}

#[test]
fn fails_when_an_action_carries_another_session_token() {
    let fixture = fixture();
    let site = Site::new();
    let other = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(OTHER_SESSION_TOKEN);
    let har = default_har(&site)
        .with_token(&other)
        .get_signed("https://looklab.test/api/session/status")
        .json();
    let har = har_path("another-token", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("another-token"));

    assert!(!success, "{output}");
    assert!(
        output.contains("other than the one recorded at sign-in"),
        "{output}"
    );
}

#[test]
fn fails_when_the_upload_carries_no_authorization() {
    let fixture = fixture();
    let site = Site::new();
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(&site)
        .upload(site.body())
        .without_authorization()
        .json();
    let har = har_path("upload-no-auth", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("upload-no-auth"));

    assert!(!success, "{output}");
    assert!(output.contains("carries no Authorization"), "{output}");
}

#[test]
fn fails_when_a_v5_signature_is_not_by_the_certified_key() {
    let fixture = fixture();
    let site = Site::new().with_certified_seed(OTHER_SESSION_SEED);
    let har = har_path("wrong-certified-key", &default_har(&site).json());
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("wrong-certified-key"),
    );

    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn accepts_a_revoke_request_with_the_same_token() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .delete_signed("https://looklab.test/api/session")
        .post_signed("https://looklab.test/api/session/revoke")
        .json();
    let har = har_path("revoke", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("revoke"));

    assert!(success, "{output}");
    assert!(
        output.contains("[expected] DELETE https://looklab.test/api/session"),
        "{output}"
    );
    assert!(
        output.contains("[expected] POST https://looklab.test/api/session/revoke"),
        "{output}"
    );
}

#[test]
fn fails_when_the_signed_time_is_not_canonical() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .get_signed_at(
            "https://looklab.test/api/session",
            &format!("+{HEADER_TIME}"),
        )
        .json();
    let har = har_path("noncanonical-time", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("noncanonical-time"));

    assert!(!success, "{output}");
    assert!(
        output.contains("not the canonical decimal Unix time"),
        "{output}"
    );
}

#[test]
fn fails_when_the_signed_time_is_far_from_the_har_start() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .get_signed("https://looklab.test/api/session")
        .started_at("2025-10-09T10:53:20.000Z")
        .json();
    let har = har_path("time-offset", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("time-offset"));

    assert!(!success, "{output}");
    assert!(output.contains("more than 5 s from its HAR"), "{output}");
}

#[test]
fn fails_when_the_har_start_time_is_malformed() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .get_signed("https://looklab.test/api/session")
        .started_at("yesterday")
        .json();
    let har = har_path("bad-start-time", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("bad-start-time"));

    assert!(!success, "{output}");
    assert!(output.contains("not an ISO 8601 UTC time"), "{output}");
}

#[test]
fn accepts_a_signed_time_within_the_har_tolerance() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site)
        .get_signed("https://looklab.test/api/session")
        .started_at("2025-10-09T08:53:23.000Z")
        .json();
    let har = har_path("time-tolerance", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("time-tolerance"));

    assert!(success, "{output}");
}

#[test]
fn accepts_a_withdraw_request_with_a_session_signature() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let challenge = Challenge::new(
        &nonce,
        &request_digest(RequestDomain::Withdraw, b"contribution-1"),
    );
    let body = serde_json::to_vec(&json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "session_signature": site.sign(&challenge).to_base64url(),
        "contribution_ids": ["contribution-1"],
    }))
    .expect("withdraw body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/withdraw", &body)
        .json();
    let har = har_path("withdraw-action", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("withdraw-action"));

    assert!(success, "{output}");
    assert!(
        output.contains("[expected] POST https://looklab.test/api/withdraw"),
        "{output}"
    );
}

/// A signature over `value` by a key the recorded sign-in did not certify.
fn wrong_key_signature(value: &[u8; 32]) -> String {
    let key = SigningKey::from_slice(&OTHER_SESSION_SEED).expect("valid P-256 scalar");
    let signature: Signature = key.sign(value);
    SessionSignature::from_slice(&signature.to_bytes())
        .expect("64-byte ECDSA signature")
        .to_base64url()
}

#[test]
fn fails_when_a_withdraw_signature_is_not_by_the_certified_key() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let challenge = Challenge::new(
        &nonce,
        &request_digest(RequestDomain::Withdraw, b"contribution-1"),
    );
    let body = serde_json::to_vec(&json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "session_signature": wrong_key_signature(challenge.as_bytes()),
        "contribution_ids": ["contribution-1"],
    }))
    .expect("withdraw body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/withdraw", &body)
        .json();
    let har = har_path("withdraw-wrong-key", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("withdraw-wrong-key"));
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_when_a_moderation_signature_is_not_by_the_certified_key() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let payload = looklab_upload::bind(&[b"proposal-1", b"approve", b"reviewed"]);
    let challenge = Challenge::new(
        &nonce,
        &request_digest(RequestDomain::ModDecision, &payload),
    );
    let body = serde_json::to_vec(&json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "session_signature": wrong_key_signature(challenge.as_bytes()),
        "proposal_id": "proposal-1",
        "decision": "approve",
        "reason": "reviewed",
    }))
    .expect("moderation body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/mod/decision", &body)
        .json();
    let har = har_path("mod-wrong-key", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mod-wrong-key"));
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_when_a_header_signature_is_not_by_the_certified_key() {
    let fixture = fixture();
    let site = Site::new();
    let path = "/api/session";
    let time = HEADER_TIME.to_string();
    let digest = request_digest(
        RequestDomain::SessionRead,
        &looklab_upload::bind(&[b"GET", path.as_bytes(), time.as_bytes()]),
    );
    let har = default_har(&site)
        .get_signed("https://looklab.test/api/session")
        .without_header("X-Looklab-Signature")
        .header(
            "X-Looklab-Signature",
            &wrong_key_signature(digest.as_bytes()),
        )
        .json();
    let har = har_path("restore-wrong-key", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("restore-wrong-key"));
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn fails_on_a_withdraw_body_without_a_session_signature() {
    let fixture = fixture();
    let site = Site::new();
    let body = serde_json::to_vec(&json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "contribution_ids": ["contribution-1"],
    }))
    .expect("withdraw body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/withdraw", &body)
        .json();
    let har = har_path("withdraw-unsigned", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("withdraw-unsigned"));

    assert!(!success, "{output}");
    assert!(output.contains("has no session_signature"), "{output}");
}

#[test]
fn accepts_a_moderation_action_with_nonce_and_signature() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let payload = looklab_upload::bind(&[b"proposal-1", b"approve", b"reviewed"]);
    let challenge = Challenge::new(
        &nonce,
        &request_digest(RequestDomain::ModDecision, &payload),
    );
    let body = serde_json::to_vec(&json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "session_signature": site.sign(&challenge).to_base64url(),
        "proposal_id": "proposal-1",
        "decision": "approve",
        "reason": "reviewed",
    }))
    .expect("moderation body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/mod/decision", &body)
        .json();
    let har = har_path("mod-action", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mod-action"));

    assert!(success, "{output}");
    assert!(
        output.contains("[expected] POST https://looklab.test/api/mod/decision"),
        "{output}"
    );
}

#[test]
fn moderation_signature_covers_the_corrected_yaml() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let corrected = "body: fujifilm/x-t5\n";
    let payload =
        looklab_upload::bind(&[b"proposal-1", b"approve", b"reviewed", corrected.as_bytes()]);
    let challenge = Challenge::new(
        &nonce,
        &request_digest(RequestDomain::ModDecision, &payload),
    );
    for (case, sent, accepted) in [
        ("mod-corrected", corrected, true),
        ("mod-correction-tampered", "body: fujifilm/x-pro3\n", false),
    ] {
        let body = serde_json::to_vec(&json!({
            "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
            "session_signature": site.sign(&challenge).to_base64url(),
            "proposal_id": "proposal-1",
            "decision": "approve",
            "reason": "reviewed",
            "correction": sent,
        }))
        .expect("moderation body");
        let har = default_har(&site)
            .post_auth("https://looklab.test/api/mod/decision", &body)
            .json();
        let har = har_path(case, &har);
        let (success, output) = run(fixture, &[har.as_path()], &state_path(case));
        assert_eq!(success, accepted, "{output}");
    }
}

#[test]
fn look_moderation_rejects_fields_from_other_actions_without_rejecting_the_signature() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = Nonce::from_bytes(SESSION_NONCE);
    let payload = looklab_upload::bind(&[b"hide", b"provia", b"reviewed"]);
    let challenge = Challenge::new(&nonce, &request_digest(RequestDomain::ModLook, &payload));
    let mut body = json!({
        "nonce": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SESSION_NONCE),
        "session_signature": site.sign(&challenge).to_base64url(),
        "look": "provia",
        "reason": "reviewed",
    });
    let request = |body: &serde_json::Value| {
        default_har(&site)
            .post_auth(
                "https://looklab.test/api/mod/look/hide",
                &serde_json::to_vec(body).expect("moderation body"),
            )
            .json()
    };
    let valid = har_path("mod-look-valid", &request(&body));
    let (success, output) = run(fixture, &[valid.as_path()], &state_path("mod-look-valid"));
    assert!(success, "{output}");

    body["rejected_contributions"] = json!({"unbound": "private data"});
    let hidden = har_path("mod-look-hidden", &request(&body));
    let (success, output) = run(fixture, &[hidden.as_path()], &state_path("mod-look-hidden"));
    assert!(!success, "{output}");
    assert!(
        output.contains("unaccounted key \"rejected_contributions\""),
        "{output}"
    );
}

#[test]
fn fails_on_a_moderation_action_without_a_nonce() {
    let fixture = fixture();
    let site = Site::new();
    let body = serde_json::to_vec(&json!({
        "session_signature": SessionSignature::from_bytes([0u8; 64]).to_base64url(),
        "reason": "reviewed",
    }))
    .expect("moderation body");
    let har = default_har(&site)
        .post_auth("https://looklab.test/api/mod/decision", &body)
        .json();
    let har = har_path("mod-no-nonce", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mod-no-nonce"));

    assert!(!success, "{output}");
    assert!(output.contains("has no nonce"), "{output}");
}

#[test]
fn a_v4_har_still_verifies_and_is_reported_as_superseded() {
    let fixture = fixture();
    let site = Site::new();
    let nonce = site.nonce;
    let send = SendManifest::canonical(vec![manifest_hash(&site.manifest)]).expect("send manifest");
    let challenge = Challenge::for_send(&nonce, &send_manifest_hash(&send));
    let assertion = assertion(
        &challenge,
        &site.origin,
        &site.rp_id,
        &site.credential_id,
        None,
        None,
    );
    let body = v4_body(&site, nonce, &send, &assertion);
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .upload(body)
        .json();
    let har = har_path("v4", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("v4"));

    assert!(success, "{output}");
    assert!(
        output.contains(
            "recorded under the superseded passkey-per-send protocol (envelope version 4)"
        ),
        "{output}"
    );
    assert!(
        output.contains("v4 upload: superseded protocol, no session token"),
        "{output}"
    );
}

#[test]
fn a_mixed_har_reports_each_send_by_version() {
    let fixture = simulation_fixture();
    let (provia, chrome) = simulation_batches(fixture);
    let v4_nonce = Nonce::from_bytes([0x44; 32]);
    let send = SendManifest::canonical(vec![manifest_hash(&provia.manifest)]).expect("send");
    let challenge = Challenge::for_send(&v4_nonce, &send_manifest_hash(&send));
    let assertion = assertion(
        &challenge,
        &provia.origin,
        &provia.rp_id,
        &provia.credential_id,
        None,
        None,
    );
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(&provia)
        .upload(v4_body(&provia, v4_nonce, &send, &assertion))
        .without_authorization()
        .upload(chrome.with_nonce(Nonce::from_bytes([0x45; 32])).body())
        .json();
    let har = har_path("mixed-versions", &har);
    let (success, output) = run(fixture, &[har.as_path()], &state_path("mixed-versions"));

    assert!(success, "{output}");
    assert!(
        output.contains("version-4 batch(es) (superseded)"),
        "{output}"
    );
    assert!(output.contains("version-5 batch(es)"), "{output}");
}

#[test]
fn marks_an_unknown_client_data_key_for_review() {
    let fixture = fixture();
    let site = Site::new().with_extra_key("animal", json!("cat"));
    let har = har_path("client-extra", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("client-extra"));

    assert!(success, "{output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains("\"animal\""), "{output}");
    assert!(output.contains("\"cat\""), "{output}");
}

#[test]
fn marks_an_unexpected_top_origin_for_review() {
    let fixture = fixture();
    let site = Site::new().with_extra_key("topOrigin", json!("https://top.test"));
    let har = har_path("top-origin", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("top-origin"));

    assert!(success, "{output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains("topOrigin"), "{output}");
    assert!(output.contains("https://top.test"), "{output}");
}

#[test]
fn marks_a_non_canonical_client_data_json_for_review() {
    let fixture = fixture();
    let site = Site::new();
    let har = default_har(&site);
    // Re-encode the same client_data_json with whitespace and a Unicode escape.
    let body = rewrite_sign_in_client_data(&site.sign_in_body(), |json| {
        json.replacen("{\"type\"", "{ \"type\"", 1)
            .replace("https://looklab.test", "https:\\u002f\\u002flooklab.test")
    });
    let mut har = har;
    har.entries[1]["request"]["postData"]["text"] =
        json!(base64::engine::general_purpose::STANDARD.encode(&body));
    let har = har_path("non-canonical", &har.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("non-canonical"));

    assert!(success, "{output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(
        output.contains("not the WebAuthn serialization"),
        "{output}"
    );
}

fn rewrite_sign_in_client_data(body: &[u8], rewrite: impl Fn(String) -> String) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(body).expect("sign-in body JSON");
    let encoded = value["client_data_json"]
        .as_str()
        .expect("client_data_json field");
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .expect("client_data_json base64url");
    let client = String::from_utf8(decoded).expect("client_data_json is UTF-8");
    let replacement = rewrite(client);
    assert!(replacement.len() <= 1024, "client_data_json stays in limit");
    value["client_data_json"] =
        json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(replacement.as_bytes()));
    serde_json::to_vec(&value).expect("sign-in body JSON")
}

#[test]
fn marks_authenticator_extensions_for_review() {
    let fixture = fixture();
    let site = Site::new().with_extensions(&[("credProtect", 1)]);
    let har = har_path("extensions", &default_har(&site).json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("extensions"));

    assert!(success, "{output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains("credProtect"), "{output}");
}

fn manual_camera(fixture: &Fixture) -> looklab_schema::ManualCamera {
    let source = std::fs::read_to_string(fixture.data.join("manuals/fujifilm-x-s10.yaml"))
        .expect("fixture manual catalog");
    let catalog = looklab_schema::validate_manual_catalog(&source).expect("valid manual catalog");
    catalog
        .camera(&BodyId::new(BODY).expect("body id"))
        .expect("documented fixture camera")
        .clone()
}

fn manual_confirmation(fixture: &Fixture) -> looklab_schema::ManualConfirmation {
    let camera = manual_camera(fixture);
    let key = looklab_schema::CapabilityKey::NativeSimulations;
    let capability = camera
        .capabilities
        .iter()
        .find(|capability| capability.key == key)
        .expect("documented native simulations");
    looklab_schema::ManualConfirmation {
        version: looklab_schema::MANUAL_CONFIRMATION_VERSION,
        camera: camera.id.clone(),
        camera_digest: camera.definition_digest(),
        firmware: looklab_schema::ReportedFirmware::new(CONFIRMATION_FIRMWARE).expect("firmware"),
        scope: looklab_schema::ConfirmationScope::Controls { keys: vec![key] },
        observations: vec![looklab_schema::ControlObservation {
            key,
            definition_digest: capability.definition_digest(&camera),
            finding: looklab_schema::Finding::Matches,
        }],
    }
}

fn confirmation_send(
    site: &Site,
    confirmation: &looklab_schema::ManualConfirmation,
) -> (SendManifest, SessionSignature) {
    let digest = confirmation.digest();
    let send = SendManifest::canonical_with_attestations(
        vec![manifest_hash(&site.manifest)],
        vec![looklab_upload::AttestationHash::from_bytes(
            *digest.as_bytes(),
        )],
    )
    .expect("send manifest");
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&send));
    (send, site.sign(&challenge))
}

fn confirmation_body(
    nonce: &Nonce,
    send: &SendManifest,
    signature: &SessionSignature,
    confirmation: &looklab_schema::ManualConfirmation,
) -> Vec<u8> {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    looklab_upload::ManualConfirmationRequest {
        nonce: engine.encode(nonce.as_bytes()),
        session_signature: *signature,
        send_manifest: engine.encode(looklab_upload::canonical_send_manifest_bytes(send)),
        confirmation: confirmation.clone(),
    }
    .canonical_bytes()
}

fn attestation_only_confirmation(
    site: &Site,
    confirmation: &looklab_schema::ManualConfirmation,
) -> (SendManifest, SessionSignature) {
    let send = SendManifest::canonical_with_attestations(
        Vec::new(),
        vec![looklab_upload::AttestationHash::from_bytes(
            *confirmation.digest().as_bytes(),
        )],
    )
    .expect("send manifest");
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&send));
    (send, site.sign(&challenge))
}

fn confirmation_har(
    site: &Site,
    send: &SendManifest,
    signature: &SessionSignature,
    body: &[u8],
) -> HarBuilder {
    HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(site)
        .upload(site.body_with(&site.nonce, send, signature))
        .confirmation(body)
}

#[test]
fn manual_confirmation_request_is_bound_to_the_send() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let confirmation = manual_confirmation(fixture);
    let (send, signature) = confirmation_send(&site, &confirmation);
    let body = confirmation_body(&site.nonce, &send, &signature, &confirmation);

    let har = har_path(
        "manual-confirmation",
        &confirmation_har(&site, &send, &signature, &body).json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-confirmation"),
    );
    assert!(success, "the bound confirmation does not verify: {output}");
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains(CONFIRMATION_FIRMWARE), "{output}");
    assert!(
        output.contains(&hex(confirmation.camera_digest.as_bytes())),
        "the camera definition digest is not printed: {output}"
    );
    assert!(
        output.contains(&hex(confirmation.observations[0]
            .definition_digest
            .as_bytes())),
        "the observation definition digest is not printed: {output}"
    );
    assert!(
        output.contains(&hex(confirmation.digest().as_bytes())),
        "the confirmation digest is not printed: {output}"
    );

    let mut altered: looklab_upload::ManualConfirmationRequest =
        serde_json::from_slice(&body).expect("confirmation body");
    altered.confirmation.firmware =
        looklab_schema::ReportedFirmware::new("9.99").expect("firmware");
    let har = har_path(
        "manual-confirmation-altered",
        &confirmation_har(&site, &send, &signature, &altered.canonical_bytes()).json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-confirmation-altered"),
    );
    assert!(
        !success,
        "an altered confirmation must not verify: {output}"
    );

    let mut extra: Value = serde_json::from_slice(&body).expect("confirmation body");
    extra["unbound"] = json!(true);
    let har = har_path(
        "manual-confirmation-extra",
        &confirmation_har(
            &site,
            &send,
            &signature,
            &serde_json::to_vec(&extra).expect("extra body"),
        )
        .json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-confirmation-extra"),
    );
    assert!(!success, "unbound content must not verify: {output}");

    let other_challenge =
        Challenge::for_send(&Nonce::from_bytes([0x56; 32]), &send_manifest_hash(&send));
    let other = site.sign(&other_challenge);
    let swapped = confirmation_body(&site.nonce, &send, &other, &confirmation);
    let har = har_path(
        "manual-confirmation-signature",
        &confirmation_har(&site, &send, &signature, &swapped).json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-confirmation-signature"),
    );
    assert!(
        !success,
        "a confirmation with a different session signature must not verify: {output}"
    );

    let canonical: Value = serde_json::from_slice(&body).expect("confirmation body");
    let mut non_canonical = serde_json::to_string_pretty(&canonical).expect("pretty json");
    non_canonical = non_canonical.replace("\"fujifilm/x-s10\"", "\"fujifilm\\/x-s10\"");
    let har = har_path(
        "manual-confirmation-non-canonical",
        &confirmation_har(&site, &send, &signature, non_canonical.as_bytes()).json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-confirmation-non-canonical"),
    );
    assert!(
        !success,
        "non-canonical request bytes must not verify: {output}"
    );
}

#[test]
fn declared_confirmation_payload_is_printed_for_review() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let mut confirmation = manual_confirmation(fixture);
    let encoded_firmware = "cHJpdmF0ZS1ieXRlcy1pbi1maXJtd2FyZQ";
    let encoded_value = "cHJpdmF0ZS1ieXRlcy1pbi1hLWNvcnJlY3RlZC1kb21haW4";
    confirmation.firmware =
        looklab_schema::ReportedFirmware::new(encoded_firmware).expect("firmware");
    confirmation.observations[0].finding = looklab_schema::Finding::Corrected {
        availability: looklab_schema::Availability::Available,
        domain: looklab_schema::CapabilityDomain::Enum {
            values: vec![encoded_value.to_owned()],
            default: None,
        },
    };

    let (send, signature) = attestation_only_confirmation(&site, &confirmation);
    let body = confirmation_body(&site.nonce, &send, &signature, &confirmation);
    let har = har_path(
        "declared-payload",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .confirmation(&body)
            .json(),
    );
    let (success, output) = run_minimal(fixture, har.as_path(), &state_path("declared-payload"));
    assert!(
        success,
        "the declared confirmation does not verify: {output}"
    );
    assert!(output.contains("REVIEW NEEDED"), "{output}");
    assert!(output.contains(encoded_firmware), "{output}");
    assert!(output.contains(encoded_value), "{output}");
}

#[test]
fn structurally_invalid_confirmations_fail() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let base = manual_confirmation(fixture);
    let key = looklab_schema::CapabilityKey::NativeSimulations;

    let mut unsupported = base.clone();
    unsupported.version += 1;

    let mut empty = base.clone();
    empty.observations.clear();
    empty.scope = looklab_schema::ConfirmationScope::Complete;

    let mut duplicate = base.clone();
    let repeated = duplicate.observations[0].clone();
    duplicate.observations.push(repeated);
    duplicate.scope = looklab_schema::ConfirmationScope::Controls {
        keys: vec![key, key],
    };

    let mut mismatched = base.clone();
    mismatched.scope = looklab_schema::ConfirmationScope::Controls {
        keys: vec![looklab_schema::CapabilityKey::WhiteBalancePresets],
    };

    let mut too_many = base.clone();
    let observation = too_many.observations[0].clone();
    too_many.observations = (0..=looklab_schema::MAX_CONFIRMATION_OBSERVATIONS)
        .map(|_| observation.clone())
        .collect();

    let mut oversized = base.clone();
    oversized.observations[0].finding = looklab_schema::Finding::Corrected {
        availability: looklab_schema::Availability::Available,
        domain: looklab_schema::CapabilityDomain::Enum {
            values: vec!["x".repeat(looklab_schema::MAX_CONFIRMATION_BYTES)],
            default: None,
        },
    };

    let cases = [
        ("unsupported-version", unsupported),
        ("empty-observations", empty),
        ("duplicate-observations", duplicate),
        ("scope-mismatch", mismatched),
        ("too-many-observations", too_many),
        ("oversized-confirmation", oversized),
    ];
    for (name, confirmation) in cases {
        let (send, signature) = attestation_only_confirmation(&site, &confirmation);
        let body = confirmation_body(&site.nonce, &send, &signature, &confirmation);
        let har = har_path(
            &format!("invalid-{name}"),
            &HarBuilder::new()
                .post("https://looklab.test/api/nonce")
                .sign_in(&site)
                .confirmation(&body)
                .json(),
        );
        let (success, output) = run_minimal(
            fixture,
            har.as_path(),
            &state_path(&format!("invalid-{name}")),
        );
        assert!(
            !success,
            "a structurally invalid confirmation ({name}) must not verify: {output}"
        );
    }
}

#[test]
fn attestation_only_har_verifies_without_a_photo_upload() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let confirmation = manual_confirmation(fixture);
    let digest = confirmation.digest();
    let send = SendManifest::canonical_with_attestations(
        Vec::new(),
        vec![looklab_upload::AttestationHash::from_bytes(
            *digest.as_bytes(),
        )],
    )
    .expect("send manifest");
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&send));
    let signature = site.sign(&challenge);
    let body = confirmation_body(&site.nonce, &send, &signature, &confirmation);
    let har = har_path(
        "attestation-only",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .confirmation(&body)
            .json(),
    );
    let (success, output) = run_minimal(fixture, har.as_path(), &state_path("attestation-only"));
    assert!(
        success,
        "an attestation-only confirmation does not verify: {output}"
    );
    assert!(output.contains("REVIEW NEEDED"), "{output}");

    let batch_declared = SendManifest::canonical_with_attestations(
        vec![manifest_hash(&site.manifest)],
        vec![looklab_upload::AttestationHash::from_bytes(
            *digest.as_bytes(),
        )],
    )
    .expect("send manifest");
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&batch_declared));
    let signature = site.sign(&challenge);
    let body = confirmation_body(&site.nonce, &batch_declared, &signature, &confirmation);
    let har = har_path(
        "attestation-only-batch",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .confirmation(&body)
            .json(),
    );
    let (success, output) = run_minimal(
        fixture,
        har.as_path(),
        &state_path("attestation-only-batch"),
    );
    assert!(
        !success,
        "a declaration without its upload must not verify: {output}"
    );
}

#[test]
fn supplied_photos_without_an_upload_are_rejected() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let confirmation = manual_confirmation(fixture);
    let digest = confirmation.digest();
    let send = SendManifest::canonical_with_attestations(
        Vec::new(),
        vec![looklab_upload::AttestationHash::from_bytes(
            *digest.as_bytes(),
        )],
    )
    .expect("send manifest");
    let challenge = Challenge::for_send(&site.nonce, &send_manifest_hash(&send));
    let signature = site.sign(&challenge);
    let body = confirmation_body(&site.nonce, &send, &signature, &confirmation);
    let har = har_path(
        "attestation-only-with-files",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .confirmation(&body)
            .json(),
    );
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("attestation-only-with-files"),
    );
    assert!(
        !success,
        "supplied photos with no upload must not verify: {output}"
    );
}

fn withdrawal_body(site: &Site, nonce: &Nonce, camera: &str) -> Vec<u8> {
    let digest = request_digest(RequestDomain::WithdrawManualConfirmation, camera.as_bytes());
    let signature = site.sign(&Challenge::new(nonce, &digest));
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    looklab_upload::ManualWithdrawalRequest {
        nonce: engine.encode(nonce.as_bytes()),
        session_signature: signature,
        camera: BodyId::new(camera).expect("camera id"),
    }
    .canonical_bytes()
}

#[test]
fn withdrawal_har_is_recognized_and_bound_to_the_camera() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let nonce = Nonce::from_bytes([0x57; 32]);
    let camera = site.manifest.body.as_str();
    let body = withdrawal_body(&site, &nonce, camera);
    let har = har_path(
        "withdrawal",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .manual_summary(camera)
            .json(),
    );
    let (success, output) = run_minimal(fixture, har.as_path(), &state_path("withdrawal"));
    assert!(success, "a bound withdrawal does not verify: {output}");
    assert!(
        output.contains(camera),
        "the withdrawal target is not printed: {output}"
    );
    assert!(
        output.contains("camera summary target"),
        "the browser's summary refresh is not audited: {output}"
    );

    let unknown = "leak/00112233445566778899aabbccddeeff";
    let body = withdrawal_body(&site, &nonce, unknown);
    let har = har_path(
        "withdrawal-unknown-camera",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .json(),
    );
    let (success, output) = run_minimal(
        fixture,
        har.as_path(),
        &state_path("withdrawal-unknown-camera"),
    );
    assert!(
        !success,
        "a matched challenge for an undocumented camera must not verify: {output}"
    );

    let body = withdrawal_body(&site, &nonce, camera);
    let spaced = String::from_utf8(body.clone())
        .expect("utf-8 body")
        .replacen(":\"", ": \"", 1);
    let har = har_path(
        "withdrawal-spaced",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(spaced.as_bytes())
            .json(),
    );
    let (success, output) = run_minimal(fixture, har.as_path(), &state_path("withdrawal-spaced"));
    assert!(
        !success,
        "a whitespace-encoded withdrawal must not verify: {output}"
    );

    let escaped = String::from_utf8(body)
        .expect("utf-8 body")
        .replace(camera, &camera.replace('/', "\\/"));
    let har = har_path(
        "withdrawal-escaped",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(escaped.as_bytes())
            .json(),
    );
    let (success, output) = run_minimal(fixture, har.as_path(), &state_path("withdrawal-escaped"));
    assert!(!success, "an escaped withdrawal must not verify: {output}");

    let data = fixture.dir.join("data-without-manuals");
    let _ = std::fs::remove_dir_all(&data);
    copy_dir(&fixture.data.join("bodies"), &data.join("bodies"));
    let body = withdrawal_body(&site, &nonce, camera);
    let har = har_path(
        "withdrawal-no-catalog",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .json(),
    );
    let (success, output) = run_minimal_with_data(
        fixture,
        har.as_path(),
        &state_path("withdrawal-no-catalog"),
        &data,
    );
    assert!(
        !success,
        "a withdrawal without a local manual catalog must not verify: {output}"
    );
}

fn manual_moderation_body(
    signer: &Site,
    nonce: &Nonce,
    camera: &looklab_schema::ManualCamera,
) -> Vec<u8> {
    let key = looklab_schema::CapabilityKey::NativeSimulations;
    let capability = camera
        .capabilities
        .iter()
        .find(|capability| capability.key == key)
        .expect("documented control");
    let definition_digest = capability.definition_digest(camera);
    let moderation = looklab_upload::ManualModeration {
        camera: camera.id.clone(),
        key,
        definition_digest,
        confirmed: true,
        evidence: looklab_schema::ModeratorEvidence {
            kind: looklab_schema::ModeratorEvidenceKind::Physical,
            url: None,
            description: "Body review confirms the documented control.".to_owned(),
            firmware_scope: looklab_schema::ModeratorFirmwareScope::Unspecified {},
        },
    };
    let digest = request_digest(
        RequestDomain::ModerateManualConfirmation,
        &moderation.canonical_bytes(),
    );
    let signature = signer.sign(&Challenge::new(nonce, &digest));
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    #[derive(serde::Serialize)]
    struct Request<'a> {
        nonce: &'a str,
        session_signature: SessionSignature,
        definition_digest: looklab_schema::Sha256Hex,
        confirmed: bool,
        evidence: Evidence<'a>,
    }
    #[derive(serde::Serialize)]
    struct Evidence<'a> {
        kind: looklab_schema::ModeratorEvidenceKind,
        description: &'a str,
        firmware_scope: looklab_schema::ModeratorFirmwareScope,
    }
    serde_json::to_vec(&Request {
        nonce: &engine.encode(nonce.as_bytes()),
        session_signature: signature,
        definition_digest,
        confirmed: true,
        evidence: Evidence {
            kind: looklab_schema::ModeratorEvidenceKind::Physical,
            description: "Body review confirms the documented control.",
            firmware_scope: looklab_schema::ModeratorFirmwareScope::Unspecified {},
        },
    })
    .expect("moderation body")
}

fn manual_moderation_har(site: &Site, signer: &Site) -> (String, HarBuilder) {
    let fixture = fixture();
    let camera = manual_camera(fixture);
    let confirmation = manual_confirmation(fixture);
    let (send, signature) = confirmation_send(site, &confirmation);
    let confirmed = confirmation_body(&site.nonce, &send, &signature, &confirmation);
    let nonce = Nonce::from_bytes([0x59; 32]);
    let body = manual_moderation_body(signer, &nonce, &camera);
    let url = format!(
        "https://looklab.test/api/manual-confirmations/{}/{}/moderate",
        camera.id.as_str(),
        "native_simulations"
    );
    let har = HarBuilder::new()
        .post("https://looklab.test/api/nonce")
        .sign_in(site)
        .upload(site.body_with(&site.nonce, &send, &signature))
        .confirmation(&confirmed)
        .post_auth(&url, &body)
        .manual_summary(camera.id.as_str());
    (url, har)
}

#[test]
fn accepts_a_manual_moderation_with_a_session_signature() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let (url, har) = manual_moderation_har(&site, &site);
    let har = har_path("manual-moderation", &har.json());
    let (success, output) = run(fixture, &[har.as_path()], &state_path("manual-moderation"));
    assert!(success, "{output}");
    assert!(
        output.contains(&url),
        "the moderation is not printed: {output}"
    );
    assert!(
        output.contains("manual moderation"),
        "the moderation is not audited: {output}"
    );
}

#[test]
fn fails_when_a_manual_moderation_signature_is_not_by_the_certified_key() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let other = site.clone().with_session_seed(OTHER_SESSION_SEED);
    let (_url, har) = manual_moderation_har(&site, &other);
    let har = har_path("manual-moderation-wrong-key", &har.json());
    let (success, output) = run(
        fixture,
        &[har.as_path()],
        &state_path("manual-moderation-wrong-key"),
    );
    assert!(!success, "{output}");
    assert!(
        output.contains("not by the certified session key"),
        "{output}"
    );
}

#[test]
fn the_camera_summary_request_is_checked() {
    let fixture = fixture();
    let site = Site::from_fixture(fixture);
    let nonce = Nonce::from_bytes([0x58; 32]);
    let camera = site.manifest.body.as_str();
    let body = withdrawal_body(&site, &nonce, camera);
    let url = format!("https://looklab.test/api/manual-confirmations/{camera}");

    let query = format!("{url}?after=1");
    let har = har_path(
        "withdrawal-summary-query",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .get(&query)
            .json(),
    );
    let (success, output) = run_minimal(
        fixture,
        har.as_path(),
        &state_path("withdrawal-summary-query"),
    );
    assert!(
        !success,
        "a camera summary with a query string must not verify: {output}"
    );

    let har = har_path(
        "withdrawal-summary-body",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .get_body(&url, b"{}")
            .json(),
    );
    let (success, output) = run_minimal(
        fixture,
        har.as_path(),
        &state_path("withdrawal-summary-body"),
    );
    assert!(
        !success,
        "a camera summary with a body must not verify: {output}"
    );

    let har = har_path(
        "withdrawal-summary-unknown-camera",
        &HarBuilder::new()
            .post("https://looklab.test/api/nonce")
            .sign_in(&site)
            .withdrawal(&body)
            .manual_summary("leak/00112233445566778899aabbccddeeff")
            .json(),
    );
    let (success, output) = run_minimal(
        fixture,
        har.as_path(),
        &state_path("withdrawal-summary-unknown-camera"),
    );
    assert!(
        !success,
        "a camera summary for an undocumented camera must not verify: {output}"
    );
}
