# SPDX-License-Identifier: AGPL-3.0-or-later
"""Synthetic `looklab-dark-chart-readout/1` files for exercising report.py.

Scenarios (expected verdict):
  pass          camera maps black to code 0, V1 floor at k = 0.03 above the dark ladder (pass)
  floor         camera output floor near code 2, dark cap RAW (fail)
  disagree      -7 frame codes 2 above the -4 frame at the same RAW signal (twelve)
  bright        -4 and -7 frames 3 stops too bright, nothing near black (reshoot)
  registration  -4 frame registration miss (reshoot)
  leak          light reaches the cap frame's RAW and JPEG (reshoot)
  narrow        chart spans under 3 stops, -4 and -7 never overlap (add-frame)
  narrow-mid    the narrow chart with a -5.5 EV frame (pass)

Usage: python3 tools/dark-chart/synthetic_readout.py OUT_DIR
"""
import base64
import json
import math
import sys
from pathlib import Path

import numpy as np

NEUTRALS = {"N1": 0.9, "N2": 0.36, "N4": 0.19, "N5": 0.1125, "N6": 0.045, "N7": 0.031}
NARROW = {"N2": 0.36, "N3": 0.25, "N4": 0.19, "N5": 0.13, "N6": 0.09, "N7": 0.05}
CHROMATIC = {"C1": (0.45, 0.05, 0.04), "C2": (0.08, 0.30, 0.07), "C3": (0.05, 0.06, 0.35), "C4": (0.60, 0.50, 0.05)}
EV = {"0": 0, "-4": -4, "-5.5": -5.5, "-7": -7, "cap": None}
LEAK = 0.0008
SIDE = 75
SITES = {"R": 8 / 36, "G": 20 / 36, "B": 8 / 36}
DN_AT_ONE = 16000.0
READ_NOISE_DN = 3.0
K = 0.03
# As-shot white-balance multipliers; a neutral's raw plane responses are their inverses, so lamp light
# and a black-level pedestal have different plane patterns, as on a real sensor.
AS_SHOT_WB = (1.9, 1.0, 1.6)
RAW_RESPONSE = 1.0 / np.array(AS_SHOT_WB)
SETTINGS = [
    ("film simulation", "Provia/Standard", "Provia/Standard"),
    ("dynamic range", "DR100", "DR100"),
    ("D-range priority", "Off", "Off"),
    ("ISO", "160", "160"),
    ("white balance", "Custom, shift R0 B0", "Custom, shift R0 B0"),
    ("highlight tone", "0", "0"),
    ("shadow tone", "0", "0"),
    ("color", "0", "0"),
    ("sharpness", "0", "0"),
    ("noise reduction", "0", "0"),
    ("clarity", "0", "0"),
    ("color chrome effect", "Off", "Off"),
    ("color chrome FX blue", "Off", "Off"),
    ("grain", "Off", "Off"),
    ("long exposure NR", "Off", None),
    ("JPEG quality", "Fine", "Fine"),
    ("colour space", "sRGB", "sRGB"),
]


def encode(y):
    y = np.clip(np.asarray(y, float), 0, 1)
    return np.where(y <= 0.0031308, 12.92 * y, 1.055 * y ** (1 / 2.4) - 0.055)


def decode(x):
    x = np.clip(np.asarray(x, float), 0, 1)
    return np.where(x <= 0.04045, x / 12.92, ((x + 0.055) / 1.055) ** 2.4)


def v1(x, k=K):
    """docs/02 §3.4 soft clip, lower shoulder k - k·tanh((k - x)/k)."""
    return np.where(x >= k, x, k - k * np.tanh((k - x) / k))


def v2(x, k=K):
    t = np.clip(x / k, 0, None)
    return np.where(x >= k, x, np.where(x <= 0, 0.0, k * t ** 3 * (6 + t * (-8 + 3 * t))))


def camera(scenario, linear, label):
    """Camera rendering in encoded code units for one channel's linear signal."""
    if scenario == "floor":
        out = np.maximum(linear, 0.0007)
    else:
        out = np.maximum(linear - 0.0004, 0.0)
    code = 255 * encode(out)
    if scenario == "disagree" and label == "-7":
        code = np.where(code >= 3, code + 2.0, code)
    return code


def pixels(rng, mean_codes):
    sd = 0.2 + 0.1 * np.asarray(mean_codes)
    corr = np.array([[1, .5, .4], [.5, 1, .5], [.4, .5, 1]])
    z = rng.normal(size=(SIDE * SIDE, 3)) @ np.linalg.cholesky(corr).T
    return np.clip(np.floor(mean_codes + sd * z + 0.5), 0, 255).astype(np.uint8)


def jpeg_stats(px):
    hist = [np.bincount(px[:, c], minlength=256).tolist() for c in range(3)]
    zero = (px == 0)
    black = zero.sum(axis=1)
    triplets, counts = np.unique(px, axis=0, return_counts=True)
    codes = px.astype(float)
    return {
        "hist": hist,
        "counts_0_8": [h[:9] for h in hist],
        "zero_fraction": zero.mean(axis=0).tolist(),
        "median": np.median(codes, axis=0).tolist(),
        "mean": codes.mean(axis=0).tolist(),
        "sd": codes.std(axis=0, ddof=1).tolist(),
        "p05": np.percentile(codes, 5, axis=0).tolist(),
        "p95": np.percentile(codes, 95, axis=0).tolist(),
        "all_zero": float(np.mean(black == 3)),
        "exactly_two_zero": float(np.mean(black == 2)),
        "exactly_one_zero": float(np.mean(black == 1)),
        "modal_triplet": triplets[np.argmax(counts)].astype(int).tolist(),
        "mean_decoded": decode(codes / 255).mean(axis=0).tolist(),
        "decoded_mean": decode(codes.mean(axis=0) / 255).tolist(),
        "triplets_b64": base64.b64encode(px.tobytes()).decode(),
    }


def raw_stats(rng, linear):
    planes = {}
    for (name, share), value in zip(SITES.items(), linear):
        count = int(round(SIDE * SIDE * share))
        mean_true = value * DN_AT_ONE
        var = mean_true + READ_NOISE_DN ** 2
        mean = mean_true + rng.normal() * math.sqrt(var / count)
        planes[name] = {"mean": mean, "var": var, "se": math.sqrt(var / count), "count": count}
    return planes


def build(scenario, seed):
    rng = np.random.default_rng(seed)
    neutrals = NARROW if scenario.startswith("narrow") else NEUTRALS
    patches = {name: ("neutral", (v, v, v)) for name, v in neutrals.items()}
    patches.update({name: ("chromatic", rgb) for name, rgb in CHROMATIC.items()})
    mid_signal = None
    frames = []
    for label, ev in EV.items():
        if label == "-5.5" and scenario != "narrow-mid":
            continue
        shift = 3 if scenario == "bright" and label in ("-4", "-7") else 0
        gain = 0.0 if ev is None else 2.0 ** (ev + shift)
        out_patches = []
        for index, (name, (kind, rgb)) in enumerate(patches.items()):
            linear = np.array(rgb) * gain
            if scenario == "leak" and label == "cap":
                linear = np.full(3, LEAK)
            codes = np.array([camera(scenario, x, label) for x in linear])
            px = pixels(rng, codes)
            planes = raw_stats(rng, linear * RAW_RESPONSE)
            measured = np.array([planes[c]["mean"] for c in "RGB"]) / DN_AT_ONE / RAW_RESPONSE
            signal = float(np.dot([0.2126, 0.7152, 0.0722], measured))
            if label == "0" and name == "N4":
                mid_signal = signal
            out_patches.append(dict(name=name, kind=kind, codes=px, planes=planes, linear=linear,
                                    measured=measured, signal=signal, index=index))
        frames.append((label, out_patches))
    readout_frames = []
    for label, out_patches in frames:
        against = {"0": None, "-4": "0", "-5.5": "-4", "-7": "-5.5" if scenario == "narrow-mid" else "-4", "cap": "-7"}
        registration = {"against": against[label],
                        "shift_px": [0.0, 0.0], "correlation": 0.99, "method": "synthetic", "ok": True}
        if label == "0":
            registration.update(correlation=None, ok=None, note="reference frame")
        if label == "cap":
            registration.update(correlation=None, ok=None, note="no structure at zero light")
        if scenario == "registration" and label == "-4":
            registration.update(shift_px=[14.0, -9.0], correlation=0.41, ok=False)
        patches_json = []
        for p in out_patches:
            stats = jpeg_stats(p["codes"])
            positive_signal = p["signal"] > 0
            pred_linear = p["measured"]
            v1_enc = (255 * encode(v1(pred_linear))).tolist()
            v2_enc = (255 * encode(v2(pred_linear))).tolist()
            chroma = p["kind"] == "neutral" or p["index"] % 2 == 0
            patches_json.append({
                "id": p["name"], "kind": p["kind"], "status": "ok",
                "jpeg_rect_inner": [100 * p["index"], 100, 100 * p["index"] + SIDE, 100 + SIDE],
                "pixels": SIDE * SIDE,
                "jpeg": stats,
                "raw": {"planes": p["planes"], "saturation_fraction": 0.0,
                        "scene_linear": p["measured"].tolist(), "scene_linear_space": "synthetic linear sRGB",
                        "signal_y": p["signal"],
                        "s_ev": math.log2(p["signal"] / mid_signal) if positive_signal else None,
                        "camera_wb": p["measured"].tolist(),
                        "wb_ratio": [p["measured"][0] / p["measured"][1], p["measured"][2] / p["measured"][1]]
                        if p["measured"][1] > 0 else None,
                        "mapping_margin_px": 18.0, "mapping_residual_px": 0.6},
                "prediction": {"available": True, "reason": None if chroma else "synthetic: no pinned WB offset",
                               "chroma_available": chroma,
                               "v1": {"encoded": v1_enc, "code": np.round(v1_enc).tolist()},
                               "v2": {"encoded": v2_enc, "code": np.round(v2_enc).tolist()},
                               "error_v1": (np.array(v1_enc) - stats["median"]).tolist(),
                               "error_v2": (np.array(v2_enc) - stats["median"]).tolist()},
            })
        shutter = {"0": 2.0, "-4": 0.125, "-5.5": 2.0 / 2 ** 5.5, "-7": 1 / 64, "cap": 1 / 64}[label]
        readout_frames.append({
            "label": label,
            "files": {"raw": f"synthetic-{label}.RAF", "jpeg": f"synthetic-{label}.JPG",
                      "raw_sha256": "0" * 64, "jpeg_sha256": "0" * 64},
            "settings": [{"name": n, "expected": e, "observed": o, "ok": None if o is None else o == e}
                         for n, e, o in SETTINGS],
            "exposure": {"shutter_s": shutter, "aperture": 8.0, "iso": 160.0},
            "jpeg_file": {"width": 6240, "height": 4160, "orientation": 1, "color_space": "sRGB",
                          "color_space_source": "synthetic", "icc_description": None, "subsampling": "4:2:2",
                          "quant_tables": [[2, 1] + [1] * 62, [2, 2] + [2] * 62]},
            "raw_file": {"cfa": "X-Trans 6x6 (synthetic)", "planes": ["R", "G", "B"], "black_level": [1024.0] * 3,
                         "black_source": "synthetic", "white_level": 16383.0, "as_shot_wb": list(AS_SHOT_WB),
                         "compression": "uncompressed"},
            "registration": registration,
            "patches": patches_json,
        })
    return {
        "schema": "looklab-dark-chart-readout/1",
        "tool": {"git_rev": "synthetic", "dirty": False},
        "mid_grey": "N4",
        "pins": {"available": True, "reason": None, "body": "synthetic/x-t4", "realization": "provia (synthetic)",
                 "look": "provia (synthetic)", "k": K, "source": "synthetic", "hashes": {"synthetic.json": "0" * 64}},
        "floor": {"k_pinned": K, "code_at_k_pinned": float(255 * encode(K * (1 - math.tanh(1)))),
                  "k_reference": 0.005, "code_at_k_reference": float(255 * encode(0.005 * (1 - math.tanh(1))))},
        "frames": readout_frames,
    }


def main(argv):
    if len(argv) != 2:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    out = Path(argv[1])
    out.mkdir(parents=True, exist_ok=True)
    scenarios = ("pass", "floor", "disagree", "bright", "registration", "leak", "narrow", "narrow-mid")
    for seed, scenario in enumerate(scenarios):
        (out / f"{scenario}.json").write_text(json.dumps(build(scenario, 1000 + seed)))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
