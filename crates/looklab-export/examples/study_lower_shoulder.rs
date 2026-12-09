// SPDX-License-Identifier: AGPL-3.0-or-later
//! Opt-in native/WASI comparison of the direct study and legacy export routes.

use looklab_color::{Rgb, RgbSpace};
use looklab_export::{DownstreamModel, OutputSpace, Transfer};
use looklab_model::experimental_render::ExperimentalLaw::{LowerC2V2, TanhSoftV1};
use looklab_model::{Look, Target};

fn main() {
    let look = Look::colorimetric();
    let space = RgbSpace::Srgb;
    let target = Target::Layered(&look);
    let export = DownstreamModel {
        space: OutputSpace::Srgb,
        transfer: Transfer::Srgb,
        hard_clip: false,
    };
    println!("law,width,input_ev,preclip_bits,linear_bits,encoded_bits,code8");
    for ev in -16..=2 {
        let input = libm::exp2(f64::from(ev));
        let xyz = space.rgb_linear_to_xyz(Rgb::new(input, input, input));
        for law in [TanhSoftV1, LowerC2V2] {
            let pixel = law.render_look(&look, xyz, space, look.clip.k).unwrap();
            println!(
                "{:?},{},{ev},\"{:x?}\",\"{:x?}\",\"{:x?}\",\"{:?}\"",
                law,
                look.clip.k,
                pixel.preclip.map(f64::to_bits),
                pixel.linear.map(f64::to_bits),
                pixel.encoded.map(f64::to_bits),
                pixel.code8
            );
        }
        // Separate legacy path, whose CAM16 round-trip is not the direct renderer.
        let production = export.target(&target, xyz).codes;
        println!(
            "ProductionExportV1,{},{ev},,,\"{:x?}\",\"{:?}\"",
            look.clip.k,
            production.map(f64::to_bits),
            production.map(|x| (255.0 * x).round() as u8)
        );
    }
}
