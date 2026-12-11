# SPDX-License-Identifier: AGPL-3.0-or-later
"""Dark-chart readout report: sections A-E, the stage verdict, then section F.

Reads the `looklab-dark-chart-readout/1` JSON written by the `dark_chart_extract`
example of looklab-cli and writes a markdown report. The comparisons and verdict
rules are the architect's dark-chart rulings of 2026-12-10 (owner report). Section E
reuses `bounds` and `rectangle` from the code-likelihood reference study and has no
decision rule. Section F scores in-camera re-renders of the 0 EV RAF through the film
simulations; it is written after the verdict and the verdict never reads it.

Usage: nix develop .#golden -c python3 tools/dark-chart/report.py [--colour-only] [--sensitivity LABEL=readout.json]... readout.json report.md
"""
import base64
import importlib.util
import json
import math
from fractions import Fraction
import sys
from pathlib import Path

import numpy as np
from scipy.optimize import minimize

SCHEMA = "looklab-dark-chart-readout/1"
FRAMES = ("0", "0-auto", "-4", "-5.5", "-7", "cap")
# The 0 EV frame shot in Auto WB: section F's colour frame and half of the WB offset look; optional.
AUTO_FRAME = "0-auto"
LIT = ("0", "-4", "-5.5", "-7")
DARK = ("-4", "-5.5", "-7")
# A chart-neutral patch counts as neutral when its white-balanced RAW r/g and b/g are within this of 1.
NEUTRAL_RATIO_TOLERANCE = 0.05
REFERENCE = (
    Path(__file__).resolve().parents[2]
    / "target/triage/next-release/black-contract/code-likelihood/reference.py"
)
E_LIMITATION = (
    "Pixels in a patch are spatially correlated (demosaic, NR, 8x8 blocks) and their "
    "scatter is processed sensor noise plus rendering, not JPEG-given-its-RAW scatter. "
    "This section exercises the pipeline and sizes the twelve-frame set; it has no "
    "decision rule."
)
V2_CAVEAT = (
    "V2 caveat: the Look's deep-shadow tone was fitted under V1 with the lower wall, "
    "so a V2 miss here does not test V2."
)
D_CHROMATIC_CAVEAT = (
    "Chromatic rows are not interpretable: on the X-T4 studio pair, saturated chart patches miss by up to "
    "82 codes in one channel while neutrals sit within a few codes. The miss comes from the Look, in colours "
    "its published uncertainty declares undetermined; the renderer and upstream terms are ruled out. "
    "Read D's neutral rows only. A, B and C do not use D."
)
F_CAVEAT = (
    "Colour test of a capture outside every fitted Look's evidence (true of a new shoot; a contributed capture "
    "is in-sample). Classes come from the RAW, never the JPEG. Patches where the camera wrote a channel at 0 "
    "are listed apart and left out of every mean and count: there the observation only says the channel is at "
    "or below 0, so a predictor that goes lower is not wrong. Patches are the unit; comparisons are paired by "
    "patch."
)
F_LIMITS = (
    "Limits: one capture and one body; the nine renders of one RAW are not nine independent observations. "
    "The thresholds are conventions fixed in advance (architect, 2026-12-10), not significance levels."
)
# A non-neutral patch is saturated when its RAW input chroma (CAM16-UCS M′ at Y = 0.18) is at least the
# lowest of the six ColorChecker saturated patches (green) on the X-T4 studio RAF of 2020-05-06 through
# X-T4 body state 7 (saturated colour study, 2026-12-10).
SATURATED_MIN_INPUT_CHROMA = 19.7747
# Simulations that desaturate: reported, outside Q2.
DESATURATING = ("eterna-bleach-bypass",)
# Q1 "layers generalize": F beats T on at least Q1_PATCH_SHARE of saturated patch-renders and has the lower
# saturated mean in at least Q1_RENDERS of the nine renders; "do not generalize" below Q1_FAIL_SHARE of
# patch-renders. Render counts are absolute, so a partial set of renders cannot reach a reading with fewer.
Q1_PATCH_SHARE = Fraction(2, 3)
Q1_RENDERS = 6
Q1_FAIL_SHARE = Fraction(1, 2)
# Q2 "P matches the fitted Look": P's saturated mean at most F's in at least this many of the eight
# non-desaturating renders.
Q2_RENDERS = 6
# Q1 and Q2 read inconclusive for the whole section when any scored render has fewer saturated patches
# than this after camera-zero exclusions; the class threshold is not lowered to fill it.
MIN_SATURATED_PER_RENDER = 6
# In-sample figures on the X-T4 studio RAF, which every fitted Look has seen, with these classes and
# revisions (saturated colour study, 2026-12-10): Q1 (F beats T, saturated patch-renders), Q2 (renders
# with P ≤ F) and saturated mean ΔE (F, P) per render.
IN_SAMPLE_Q1 = (93, 95)
IN_SAMPLE_Q2 = (3, 8)
IN_SAMPLE_SATURATED = {
    "provia": (7.04, 6.78), "astia": (6.40, 5.30), "classic-chrome": (5.63, 7.54),
    "classic-negative": (8.78, 9.66), "eterna": (3.32, 5.20), "eterna-bleach-bypass": (5.35, 14.37),
    "pro-neg-hi": (5.13, 5.17), "pro-neg-std": (4.07, 5.23), "velvia": (12.86, 9.31),
}
# As-shot WB multipliers of each body's single-render training images, as (ln r/g, ln b/g) ranges, with
# the margin the architect fixed before any frame existed (0.10, five times the 0.02 capture WB prior sd).
# X-M1: the 16 training blobs of body_realization:fujifilm/x-m1/1/provia@8 (evidence membership e16e7b32,
# production, 2026-12-11). A colour frame strictly inside the expanded box is in regime.
TRAINED_WB = {"fujifilm/x-m1": ((0.1812, 0.2031), (1.0253, 1.0886))}
TRAINED_WB_MARGIN = 0.10
SINGLE_RENDER_LIMITS = (
    "Limits: one render of one capture, on the body that supplies 26 of Provia's 30 images, so it speaks to this "
    "realization and not to the family. The thresholds are conventions fixed in advance (architect, 2026-12-11), "
    "not significance levels."
)
G_CAVEAT = (
    "Descriptive, no rule: one capture carries its own capture nuisance (prior sd 0.02 in each log gain), at one "
    "light. Gains are natural-log multipliers on the white-balanced camera R and B that zero the grey patches' "
    "predicted-minus-observed a′b′ under the pinned Look, with no fitted WB offset applied."
)
LUMA = np.array([0.2126, 0.7152, 0.0722])


class ReadoutError(Exception):
    pass


# sRGB (IEC 61966-2-1) and Adobe RGB (1998) transfer functions on [0, 1].
def decode(x, space):
    x = np.clip(np.asarray(x, dtype=float), 0.0, 1.0)
    if space.lower().startswith("adobe"):
        return x ** (563.0 / 256.0)
    return np.where(x <= 0.04045, x / 12.92, ((x + 0.055) / 1.055) ** 2.4)


def encode(y, space):
    y = np.clip(np.asarray(y, dtype=float), 0.0, 1.0)
    if space.lower().startswith("adobe"):
        return y ** (256.0 / 563.0)
    return np.where(y <= 0.0031308, 12.92 * y, 1.055 * y ** (1 / 2.4) - 0.055)


def v1_floor_code(k):
    """255 * encode(k * (1 - tanh 1)): V1's output at zero pre-clip signal (docs/02 §3.4)."""
    return float(255.0 * encode(k * (1.0 - math.tanh(1.0)), "sRGB"))


def load(path):
    data = json.loads(Path(path).read_text())
    if data.get("schema") != SCHEMA:
        raise ReadoutError(f"schema {data.get('schema')!r}, expected {SCHEMA!r}")
    for key in ("frames", "pins", "floor", "mid_grey"):
        if key not in data:
            raise ReadoutError(f"missing top-level field {key!r}")
    labels = [frame["label"] for frame in data["frames"]]
    for label in labels:
        if label not in FRAMES:
            raise ReadoutError(f"unknown frame label {label!r}")
    if len(set(labels)) != len(labels):
        raise ReadoutError("duplicate frame labels")
    if "0" not in labels:
        raise ReadoutError("the 0 EV frame is required")
    for frame in data["frames"]:
        for key in ("settings", "jpeg_file", "raw_file", "patches", "registration"):
            if key not in frame:
                raise ReadoutError(f"frame {frame['label']}: missing {key!r}")
        for patch in frame["patches"]:
            for key in ("id", "kind", "status", "pixels", "jpeg", "raw", "prediction"):
                if key not in patch:
                    raise ReadoutError(f"frame {frame['label']} patch {patch.get('id')}: missing {key!r}")
    return data


def table(header, rows):
    out = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    out += ["| " + " | ".join(str(cell) for cell in row) + " |" for row in rows]
    return "\n".join(out)


def fmt(x, digits=2):
    if x is None:
        return "–"
    if isinstance(x, (list, tuple, np.ndarray)):
        return "/".join(fmt(v, digits) for v in x)
    if isinstance(x, bool):
        return "yes" if x else "no"
    if isinstance(x, (int, np.integer)):
        return str(int(x))
    return f"{x:.{digits}f}"


def ok_patches(frame):
    return [p for p in frame["patches"] if p["status"] == "ok"]


def planes(patch):
    return patch["raw"]["planes"]


def raw_positive(patch):
    return all(p["se"] > 0 and p["mean"] / p["se"] > 5 for p in planes(patch).values())


def neutral_code(patch):
    return float(np.median(patch["jpeg"]["median"]))


def zero_min(patch):
    return min(patch["jpeg"]["zero_fraction"])


def s_sigma(patch):
    """EV uncertainty of s from the G plane's relative standard error."""
    g = planes(patch).get("G") or planes(patch).get("G1")
    if not g or g["mean"] <= 0:
        return None
    return g["se"] / g["mean"] / math.log(2)


def interpolate(curve, s, channel):
    """Code, local slope and larger bracketing σ_s of a frame's code-vs-s curve at s; None outside its range."""
    points = sorted(curve, key=lambda r: r["s"])
    if not points or s < points[0]["s"] or s > points[-1]["s"]:
        return None
    for a, b in zip(points, points[1:] + points[-1:]):
        if a["s"] <= s <= b["s"]:
            width = b["s"] - a["s"]
            slope = (b["median"][channel] - a["median"][channel]) / width if width > 0 else 0.0
            code = a["median"][channel] + slope * (s - a["s"])
            sigma = max(a["sigma"] or 0.0, b["sigma"] or 0.0)
            return code, slope, sigma
    return None


def monotone_breaks(curve, value):
    """Adjacent pairs in s order whose value falls by more than 1 code + |local slope|·σ_s.

    The allowance is the cross-frame consistency test's; the local slope is the secant over the
    pair's neighbours.
    """
    curve = sorted(curve, key=lambda r: r["s"])
    breaks = []
    for i in range(len(curve) - 1):
        a, b = curve[i], curve[i + 1]
        drop = value(a) - value(b)
        if drop <= 0:
            continue
        lo, hi = curve[max(i - 1, 0)], curve[min(i + 2, len(curve) - 1)]
        slope = (value(hi) - value(lo)) / (hi["s"] - lo["s"]) if hi["s"] > lo["s"] else 0.0
        tolerance = 1 + abs(slope) * math.hypot(a.get("sigma") or 0.0, b.get("sigma") or 0.0)
        if drop > tolerance:
            breaks.append((a, b, drop, tolerance))
    return breaks


class Report:
    def __init__(self, data):
        self.data = data
        self.frames = {frame["label"]: frame for frame in data["frames"]}
        self.lines = []
        self.findings = {}
        self.neutral = set()

    def out(self, text=""):
        self.lines.append(text)

    def is_neutral(self, patch):
        return patch["id"] in self.neutral

    def frame_rows(self, label):
        """Neutral patches of a lit frame with their RAW-relative exposure s."""
        frame = self.frames.get(label)
        if frame is None:
            return []
        return [dict(frame=label, id=p["id"], s=p["raw"]["s_ev"], sigma=s_sigma(p),
                     median=p["jpeg"]["median"], zero=p["jpeg"]["zero_fraction"],
                     signal=p["raw"]["signal_y"], positive=raw_positive(p))
                for p in ok_patches(frame) if self.is_neutral(p) and p["raw"].get("s_ev") is not None]

    def settings(self):
        self.out("## Settings and encoding")
        failures, unverified = [], []
        for label in FRAMES:
            frame = self.frames.get(label)
            if frame is None:
                if label != AUTO_FRAME:
                    self.out(f"- Frame {label}: missing.")
                continue
            rows = []
            for row in frame["settings"]:
                state = {True: "ok", False: "**WRONG**", None: "not recorded"}[row["ok"]]
                rows.append([row["name"], row["expected"], row["observed"] or "–", state])
                if row["ok"] is False:
                    failures.append(f"{label}: {row['name']} = {row['observed']} (expected {row['expected']})")
                elif row["ok"] is None:
                    unverified.append(f"{label}: {row['name']}")
            jf = frame["jpeg_file"]
            self.out(f"### Frame {label}")
            self.out(
                f"JPEG {jf['width']}×{jf['height']}, colour space {jf['color_space']} "
                f"(from {jf['color_space_source']}), subsampling {jf['subsampling']}, "
                f"{len(jf['quant_tables'])} quantization tables (first DC/AC: "
                f"{', '.join(str(t[0]) + '/' + str(t[1]) for t in jf['quant_tables'])}). "
                f"RAW {frame['raw_file']['cfa']}, black {fmt(frame['raw_file']['black_level'], 1)} "
                f"({frame['raw_file']['black_source']}), white {fmt(frame['raw_file']['white_level'], 0)}, "
                f"compression {frame['raw_file'].get('compression') or 'not recorded'}."
            )
            exposure = frame.get("exposure", {})
            self.out(
                f"Exposure: shutter {fmt(exposure.get('shutter_s'), 5)} s, "
                f"f/{fmt(exposure.get('aperture'), 1)}, ISO {fmt(exposure.get('iso'), 0)}."
            )
            self.out()
            self.out(table(["Setting", "Expected", "Observed", "Check"], rows))
            self.out()
        self.findings["settings_wrong"] = failures
        if failures:
            self.out("**Settings that differ from the checklist:** " + "; ".join(failures))
        if unverified:
            self.out("Not recorded in the files (unverified): " + "; ".join(unverified))
        self.out()

    def neutrality(self):
        self.out("## Patch neutrality")
        self.out(f"Neutral = chart-neutral and white-balanced RAW r/g, b/g within ±{NEUTRAL_RATIO_TOLERANCE} of 1 "
                 "in the 0 EV frame. The JPEG is not used.")
        self.out()
        rows = []
        for patch in ok_patches(self.frames["0"]):
            ratio = patch["raw"].get("wb_ratio")
            raw_neutral = ratio is not None and all(abs(r - 1) <= NEUTRAL_RATIO_TOLERANCE for r in ratio)
            neutral = patch["kind"] == "neutral" and raw_neutral
            if neutral:
                self.neutral.add(patch["id"])
            note = ""
            if patch["kind"] == "neutral" and not raw_neutral:
                note = "chart-neutral, RAW ratio off: treated as chromatic"
            rows.append([patch["id"], patch["kind"], fmt(ratio, 3), "yes" if neutral else "no", note])
        self.out(table(["Patch", "Chart", "RAW r/g / b/g", "Neutral", "Note"], rows))
        self.out()

    def registration(self):
        self.out("## Registration")
        misses = []
        rows = []
        for label in FRAMES:
            frame = self.frames.get(label)
            if frame is None:
                continue
            reg = frame["registration"]
            state = {True: "ok", False: "**MISS**", None: "not checkable"}[reg.get("ok")]
            rows.append([label, reg.get("against") or "–", fmt(reg.get("shift_px")), fmt(reg.get("correlation"), 3),
                         reg.get("method", "–"), state, reg.get("note") or ""])
            if reg.get("ok") is False:
                misses.append(f"frame {label} against {reg.get('against')}")
        self.out(table(["Frame", "Against", "Shift px", "Correlation", "Method", "Check", "Note"], rows))
        self.out()
        margin_rows = []
        for label in FRAMES:
            frame = self.frames.get(label)
            if frame is None:
                continue
            for patch in frame["patches"]:
                raw = patch["raw"]
                margin, residual = raw.get("mapping_margin_px"), raw.get("mapping_residual_px")
                bad = margin is not None and residual is not None and residual > margin
                if bad:
                    misses.append(f"frame {label} patch {patch['id']}: residual {residual:.1f} px > margin {margin:.1f} px")
                if label == "0":
                    margin_rows.append([patch["id"], patch["status"], fmt(margin, 1), fmt(residual, 2),
                                        "**MISS**" if bad else "ok"])
        self.out("Mapping margins (0 EV rectangles, reused for every frame):")
        self.out()
        self.out(table(["Patch", "Status", "Margin px", "Residual px", "Check"], margin_rows))
        self.out()
        self.findings["registration_misses"] = misses
        if misses:
            self.out("**Registration miss:** " + "; ".join(misses) + ". This is a reshoot, not a result.")
            self.out()

    def section_a(self):
        self.out("## A. Zero light (cap frame)")
        frame = self.frames.get("cap")
        if frame is None or not ok_patches(frame):
            self.out("Cap frame missing: A, the cap part of Pass and the cap Fail test are unavailable.")
            self.findings["cap"] = None
            self.out()
            return
        patches = ok_patches(frame)
        hist = np.sum([np.array(p["jpeg"]["hist"]) for p in patches], axis=0)
        total = hist.sum(axis=1)
        zero = hist[:, 0] / total
        median = [int(np.searchsorted(np.cumsum(h), t / 2.0)) for h, t in zip(hist, total)]
        plane_rows, cap_means = [], {}
        for name in planes(patches[0]):
            n = sum(p["raw"]["planes"][name]["count"] for p in patches)
            mean = sum(p["raw"]["planes"][name]["mean"] * p["raw"]["planes"][name]["count"] for p in patches) / n
            # Pooled variance about the pooled mean, from per-patch means and variances.
            ss = sum(
                p["raw"]["planes"][name]["count"]
                * (p["raw"]["planes"][name]["var"] + (p["raw"]["planes"][name]["mean"] - mean) ** 2)
                for p in patches
            )
            se = math.sqrt(ss / n / n)
            cap_means[name] = (mean, se)
            plane_rows.append([name, n, fmt(mean, 3), fmt(se, 3)])
        self.out(f"Pooled over {len(patches)} patches, {int(total[0])} JPEG pixels.")
        self.out()
        self.out(table(["Channel", "Zero fraction", "Median code"],
                       [[c, fmt(z, 4), m] for c, z, m in zip("RGB", zero, median)]))
        self.out()
        self.out(table(["Plane", "Sites", "Black-subtracted mean DN (rawler black)", "SE"], plane_rows))
        self.out()
        dark = self.cap_light_test(cap_means)
        worst_zero = min(((p["jpeg"]["zero_fraction"][c], p["id"], "RGB"[c], p["jpeg"]["median"][c])
                          for p in patches for c in range(3)))
        worst_raw = max(((abs(v["mean"]) / v["se"] if v["se"] > 0 else math.inf, p["id"], name, v["mean"], v["se"])
                         for p in patches for name, v in planes(p).items()))
        self.out(f"Worst single patch and channel: {worst_zero[1]} {worst_zero[2]}, zero fraction {worst_zero[0]:.4f}, "
                 f"median {worst_zero[3]:.0f}. Worst RAW plane: {worst_raw[1]} {worst_raw[2]}, "
                 f"mean {worst_raw[3]:.3f} ± {worst_raw[4]:.3f} DN ({worst_raw[0]:.1f} SE).")
        self.out()
        self.findings["cap"] = dict(zero=zero.tolist(), median=median, raw_dark=dark)

    def cap_light_test(self, cap_means):
        """The cap's plane means as a common pedestal plus a component proportional to the lamp's raw plane
        ratios; light is detected when that component exceeds 3 SE above zero (one-sided)."""
        self.out("**Cap darkness test, changed twice after the data (architect, 2026-12-11).** First change: the former "
                 "test (\"within 3 SE of zero\") asked for an exact zero mean at the precision of 1.5 M sites, not "
                 "whether light reached the sensor; an equal offset on every plane is a pedestal. Second change: a gate "
                 "at 1% of the darkest lit neutral was withdrawn, because that neutral is under 1 DN and 1% of it is "
                 "finer than the sensor's own plane-to-plane pedestal differences, so no cap frame could certify it. "
                 "The cap's plane means are fitted as a common pedestal plus a light-like component proportional to "
                 "the 0 EV frame's un-white-balanced plane ratios (what leaked light from this lamp would look like). "
                 "Light is detected when that component exceeds 3 SE above zero; it cannot be negative, so the test is "
                 "one-sided. SE is scaled by the fit's dispersion when it exceeds 1. Whether the cap is a good enough "
                 "black level is a sensitivity run, not a threshold (see the end of the report).")
        self.out()
        names = list(cap_means)
        reference = next((n for n in names if n.startswith("G")), names[0])
        neutrals0 = [p for p in ok_patches(self.frames["0"]) if self.is_neutral(p) and planes(p)[reference]["mean"] > 0]
        if not neutrals0:
            self.out("Not testable: no 0 EV neutral for the lamp ratios.")
            self.out()
            return False
        ratio = {n: float(np.median([planes(p)[n]["mean"] / planes(p)[reference]["mean"] for p in neutrals0]))
                 for n in names}
        weights = np.array([1.0 / max(cap_means[n][1], 1e-12) ** 2 for n in names])
        design = np.array([[1.0, ratio[n]] for n in names])
        y = np.array([cap_means[n][0] for n in names])
        normal = design.T @ (weights[:, None] * design)
        cov = np.linalg.inv(normal)
        pedestal, light = cov @ (design.T @ (weights * y))
        residual = y - design @ np.array([pedestal, light])
        dispersion = max(1.0, float(np.sum(weights * residual ** 2)) / max(len(names) - 2, 1))
        light_se = math.sqrt(cov[1, 1] * dispersion)
        pedestal_se = math.sqrt(cov[0, 0] * dispersion)
        bound = abs(light) + 3 * light_se
        detected = light > 3 * light_se
        self.findings["cap_bound"] = {n: bound * ratio[n] for n in names}
        self.out(table(["Plane", "Cap mean DN", "Lamp ratio (0 EV neutrals, /" + reference + ")",
                        "Light-like component DN", "Leak it cannot exclude DN"],
                       [[n, fmt(cap_means[n][0], 4), fmt(ratio[n], 3), fmt(light * ratio[n], 4),
                         fmt(bound * ratio[n], 4)] for n in names]))
        self.out()
        self.out(f"Light-like component {light:+.4f} ± {light_se:.4f} DN (on {reference}): light "
                 f"**{'detected' if detected else 'not detected'}**. Pedestal against rawler's black: "
                 f"{pedestal:.4f} ± {pedestal_se:.4f} DN on every plane, a fact about this body.")
        self.out()
        return not detected

    def section_b(self):
        self.out("## B. Measured neutral transfer")
        rows = [r for label in LIT for r in self.frame_rows(label)]
        rows.sort(key=lambda r: r["s"])
        self.out(table(["s (EV)", "σ_s", "Frame", "Patch", "Median R/G/B", "Zero fraction R/G/B"],
                       [[fmt(r["s"], 2), fmt(r["sigma"], 3), r["frame"], r["id"], fmt(r["median"], 0),
                         fmt(r["zero"], 3)] for r in rows]))
        self.out()
        black = self.data.get("black_adjust")
        if black:
            self.out("Black level of the lit frames: the cap frame's plane means ("
                     + ", ".join(f"{name} {value:.4f}" for name, value in black["dn"].items())
                     + " DN against rawler's black), not rawler's black.")
            self.out()
        # Monotone within each frame; frame-to-frame differences are the consistency test below.
        violations = []
        for label in LIT:
            curve = self.frame_rows(label)
            for c, name in enumerate("RGB"):
                for a, b, drop, tolerance in monotone_breaks(curve, lambda r, c=c: r["median"][c]):
                    violations.append(f"{label} {name}: {a['id']} s={a['s']:.2f} code {a['median'][c]:.0f} > "
                                      f"{b['id']} s={b['s']:.2f} code {b['median'][c]:.0f} (fall {drop:.0f}, "
                                      f"allowance {tolerance:.2f})")
        monotone = not violations
        self.out("**Within-frame monotonicity, respecified after the data (architect, 2026-12-11):** a fall counts "
                 "only beyond 1 code + |local slope|·σ_s, the cross-frame test's allowance. The former strict test was "
                 "stricter than the cross-frame one; the case that tripped it was one blue code between two grey chips "
                 "whose RAW b/g differ by 3.7%, which alone is worth about 1.4 codes.")
        self.out("Monotone in s within each frame (every channel): "
                 + ("yes." if monotone else "**no**: " + "; ".join(violations)))
        # Plateau: the darkest positive-signal patches hold one positive code while their RAW signal
        # differs by more than three combined standard errors of s.
        plateau = []
        positive = [r for r in rows if r["positive"]]
        for c, name in enumerate("RGB"):
            run = []
            for r in positive:
                if run and r["median"][c] != run[0]["median"][c]:
                    break
                run.append(r)
            if len(run) >= 2 and run[0]["median"][c] >= 1:
                spread = run[-1]["s"] - run[0]["s"]
                resolution = 3 * math.hypot(run[0]["sigma"] or 0.0, run[-1]["sigma"] or 0.0)
                if spread > resolution:
                    plateau.append(f"{name} holds code {run[0]['median'][c]:.0f} from s={run[0]['s']:.2f} to "
                                   f"s={run[-1]['s']:.2f} over {len(run)} patches (resolution {resolution:.3f} EV)")
        self.out("Positive plateau while RAW signal falls: " + ("**yes**: " + "; ".join(plateau) if plateau else "no."))
        self.out()
        # Consistency: each patch of one dark frame against another dark frame's curve at the same s,
        # inside that curve's range, allowing 1 code + |local slope|·σ_s.
        comparisons = []
        for a_label in DARK:
            curve = self.frame_rows(a_label)
            if len(curve) < 2:
                continue
            for b_label in DARK:
                if b_label == a_label:
                    continue
                for b in self.frame_rows(b_label):
                    channels = []
                    for c in range(3):
                        hit = interpolate(curve, b["s"], c)
                        if hit is None:
                            break
                        code, slope, sigma = hit
                        tolerance = 1 + abs(slope) * math.hypot(sigma, b["sigma"] or 0.0)
                        channels.append((b["median"][c] - code, tolerance))
                    if len(channels) == 3:
                        comparisons.append(dict(curve=a_label, frame=b_label, id=b["id"], s=b["s"], channels=channels))
        if comparisons:
            self.out(table(["Patch", "Frame", "s", "Curve of frame", "Difference R/G/B (codes)", "Tolerance R/G/B", "Agrees"],
                           [[r["id"], r["frame"], fmt(r["s"]), r["curve"], fmt([d for d, _ in r["channels"]]),
                             fmt([t for _, t in r["channels"]]),
                             "yes" if all(abs(d) <= t for d, t in r["channels"]) else "**no**"] for r in comparisons]))
        else:
            self.out("No patch of one dark frame falls inside another dark frame's s range: cross-frame consistency "
                     "is untested. One intermediate frame at about −5.5 EV closes the gap.")
        disagree = [r for r in comparisons if any(abs(d) > t for d, t in r["channels"])]
        self.out()
        self.findings["b"] = dict(monotone=monotone, plateau=plateau, comparisons=len(comparisons),
                                  disagree=disagree)

    def section_c(self):
        self.out("## C. V1 feasibility (no fit)")
        floor = self.data["floor"]
        floors = [("k = 0.005", floor["k_reference"], floor["code_at_k_reference"])]
        if floor.get("k_pinned") is not None:
            floors.insert(0, (f"pinned k = {floor['k_pinned']:.4g}", floor["k_pinned"], floor["code_at_k_pinned"]))
        else:
            self.out("Pinned k unavailable: " + (self.data["pins"].get("reason") or "no pins") + ".")
        for _, k, code in floors:
            if abs(v1_floor_code(k) - code) > 1e-6:
                raise ReadoutError(f"floor at k={k}: readout {code}, recomputed {v1_floor_code(k)}")
        self.out("V1's floor is 255·encode(k·(1 − tanh 1)): " +
                 ", ".join(f"{name}: code {code:.2f}" for name, _, code in floors) + ".")
        self.out("A valid positive-lightness V1 prediction has at least one channel above that floor, so a patch with "
                 "positive RAW signal (mean/SE > 5 on every plane, each with its own site count) and all three channel "
                 "medians below it is V1-infeasible. One or two channels below the floor is not a violation.")
        self.out()
        flagged = {name: [] for name, _, _ in floors}
        rows = []
        for label in LIT:
            frame = self.frames.get(label)
            if frame is None:
                continue
            for patch in ok_patches(frame):
                positive = raw_positive(patch)
                ratios = "/".join(f"{v['mean'] / v['se']:.1f}({v['count']})" if v["se"] > 0 else "–"
                                  for v in planes(patch).values())
                medians = patch["jpeg"]["median"]
                marks = []
                for name, _, code in floors:
                    if positive and all(m < code for m in medians):
                        flagged[name].append(dict(frame=label, id=patch["id"], neutral=self.is_neutral(patch),
                                                  gap=code - max(medians)))
                        marks.append(f"all channels below {name}")
                if marks or min(medians) < floors[-1][2]:
                    rows.append([label, patch["id"], "neutral" if self.is_neutral(patch) else "chromatic", ratios,
                                 fmt(medians, 0), "yes" if positive else "no", "; ".join(marks) or "–"])
        self.out(table(["Frame", "Patch", "Kind", "RAW mean/SE per plane (sites)", "Median R/G/B",
                        "RAW positive", "V1-infeasible"], rows))
        self.out()
        for name, _, code in floors:
            hits = flagged[name]
            neutral = sum(1 for f in hits if f["neutral"])
            self.out(f"V1-infeasible at {name}: {neutral} neutral, {len(hits) - neutral} chromatic" +
                     (" (" + ", ".join(f"{f['frame']}/{f['id']} {f['gap']:.2f} codes below" for f in hits) + ")"
                      if hits else "") + ".")
        self.out()
        failing, by_plane, examined = 0, {}, 0
        for label in LIT:
            for patch in ok_patches(self.frames.get(label) or {"patches": []}):
                examined += 1
                weak = [name for name, v in planes(patch).items() if not (v["se"] > 0 and v["mean"] / v["se"] > 5)]
                if weak:
                    failing += 1
                    for name in weak:
                        by_plane[name] = by_plane.get(name, 0) + 1
        self.out(f"Patches failing the per-plane RAW signal test (mean/SE ≤ 5 on a plane), lit frames: {failing} of "
                 f"{examined}" + (" (" + ", ".join(f"{name} plane {n}" for name, n in sorted(by_plane.items())) + ")"
                                  if by_plane else "") + ".")
        infeasible = flagged[floors[0][0]]
        self.findings["c"] = dict(primary=floors[0][0], infeasible=infeasible,
                                  near_floor=bool(infeasible) and all(f["gap"] <= 1.0 for f in infeasible),
                                  totals={name: len(hits) for name, hits in flagged.items()})

    def section_d(self):
        self.out("## D. Unaided prediction at the pins")
        pins = self.data["pins"]
        if not pins.get("available"):
            self.out("Unavailable: " + (pins.get("reason") or "no pins") + ".")
            self.out()
            return
        self.out(f"Pins: body {pins['body']}, realization {pins['realization']}, Look {pins['look']}, "
                 f"k = {fmt(pins.get('k'), 4)}, source {pins['source']}.")
        if pins.get("composition"):
            self.out(f"Composition: {pins['composition']}. This is not a full as-shipped realization.")
        if pins.get("reason"):
            self.out(f"**{pins['reason']}**")
        for name, digest in sorted((pins.get("hashes") or {}).items()):
            self.out(f"- `{name}` sha256 `{digest}`")
        self.out()
        self.out(V2_CAVEAT)
        self.out()
        self.out(f"**{D_CHROMATIC_CAVEAT}**")
        self.out()
        notes = sorted({patch["prediction"]["firmware_note"] for frame in self.frames.values()
                        for patch in frame["patches"] if patch["prediction"].get("firmware_note")})
        for note in notes:
            self.out(f"**Every row: {note}.**")
            self.out()
        rows = []
        for label in FRAMES:
            frame = self.frames.get(label)
            if frame is None:
                continue
            space = frame["jpeg_file"]["color_space"]
            for patch in ok_patches(frame):
                pred = patch["prediction"]
                if not pred.get("available"):
                    rows.append([label, patch["id"], "–", "–", "–", pred.get("reason") or "unavailable"])
                    continue
                observed = np.array(patch["jpeg"]["median"], float)
                if pred.get("chroma_available", True):
                    scope = "RGB" if self.is_neutral(patch) else "chromatic: not interpretable (see above)"
                    rows.append([label, patch["id"], fmt(observed, 0), fmt(pred["error_v1"], 2),
                                 fmt(pred["error_v2"], 2), scope])
                else:
                    obs_l = lightness_code(observed, space)
                    rows.append([label, patch["id"], fmt(obs_l, 1),
                                 fmt(lightness_code(np.array(pred["v1"]["encoded"]), space) - obs_l, 2),
                                 fmt(lightness_code(np.array(pred["v2"]["encoded"]), space) - obs_l, 2),
                                 "lightness only: " + (pred.get("reason") or "no pinned WB offset")])
        self.out(table(["Frame", "Patch", "Observed median", "V1 error (codes)", "V2 error (codes, see caveat)", "Scope"],
                       rows))
        self.out()
        self.out("Lightness-only rows compare 255·encode(Σ w·decode(code/255)) with Rec. 709 weights w, "
                 "for prediction and observation alike.")
        self.out()

    def section_e(self):
        self.out("## E. Encoded-RGB Gaussian vs fixed ν = 4 Student-t (descriptive only)")
        self.out(E_LIMITATION)
        self.out()
        if not REFERENCE.is_file():
            self.out(f"Unavailable: reference study code not found at `{REFERENCE}`.")
            self.out()
            return
        spec = importlib.util.spec_from_file_location("code_likelihood_reference", REFERENCE)
        reference = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(reference)
        train = e_inputs(self.frames.get("-4"), self.is_neutral)
        test = e_inputs(self.frames.get("-7"), self.is_neutral)
        if not train or not test:
            self.out("Unavailable: needs −4 and −7 frames with at least one patch whose channel median is ≤ 8 "
                     f"(−4: {len(train)} patches, −7: {len(test)} patches).")
            self.out()
            return
        self.out("Fit on −4: " + ", ".join(p["id"] for p in train) + ". Scored on −7: " +
                 ", ".join(p["id"] for p in test) + ".")
        self.out()
        results = {}
        for model, nu in (("encoded_normal", 0), ("encoded_t4", 4)):
            theta, mus, nll = fit_shared(reference, model, nu, train)
            scored = []
            for patch in test:
                mu, patch_nll = fit_location(reference, model, nu, theta, patch)
                black, partial = zero_masses(reference, model, nu, theta, mu)
                scored.append(dict(id=patch["id"], n=patch["n"], logscore=-patch_nll, mu=mu,
                                   predicted_black=black, predicted_partial=partial))
            results[model] = dict(theta=theta, train_nll=nll, scored=scored)
        rows = []
        for a, b in zip(results["encoded_normal"]["scored"], results["encoded_t4"]["scored"]):
            patch = next(p for p in test if p["id"] == a["id"])
            rows.append([a["id"], a["n"], fmt(a["logscore"], 1), fmt(b["logscore"], 1),
                         fmt(b["logscore"] - a["logscore"], 2),
                         fmt(patch["all_zero"], 4), fmt(a["predicted_black"], 4), fmt(b["predicted_black"], 4),
                         fmt(patch["partial_zero"], 4), fmt(a["predicted_partial"], 4), fmt(b["predicted_partial"], 4)])
        self.out(table(["−7 patch", "Pixels", "Log-score normal", "Log-score t4", "t4 minus normal",
                        "All-zero obs", "pred normal", "pred t4", "Partial-zero obs", "pred normal", "pred t4"], rows))
        self.out()
        for model, result in results.items():
            d = np.exp(result["theta"][:3])
            self.out(f"{model}: per-channel scale {fmt(d, 3)} codes, correlation parameters "
                     f"{fmt(np.tanh(result['theta'][3:6]), 3)}, −4 training NLL per pixel {result['train_nll']:.4f}.")
        favour = sum(1 for r in rows if float(r[4]) > 0)
        self.out()
        self.out(f"Patches with the higher log-score under t4: {favour} of {len(rows)}. No decision follows from this.")
        self.out()

    def verdict(self):
        self.out("## Usability")
        conditions = []
        frame0 = self.frames["0"]
        settings_ok = not self.findings["settings_wrong"]
        conditions.append(("Settings and encoding verified from the files (no recorded value wrong)", settings_ok))
        unclipped = all(p["raw"]["saturation_fraction"] == 0 and max(p["jpeg"]["median"]) < 255
                        for p in ok_patches(frame0))
        conditions.append(("0 EV frame unclipped (RAW saturation 0, no channel median 255)", unclipped))
        dark = [p for label in DARK if label in self.frames for p in ok_patches(self.frames[label])]
        neutral = [p for p in dark if self.is_neutral(p)]
        black = [p for p in neutral if zero_min(p) >= 0.95]
        low = [p for p in neutral if 1 <= neutral_code(p) <= 8]
        mid = [p for p in neutral if 9 <= neutral_code(p) <= 30]
        conditions.append((f"≥ 1 neutral patch with zero fraction ≥ 0.95 ({len(black)})", len(black) >= 1))
        conditions.append((f"≥ 2 neutral patches with median 1–8 ({len(low)})", len(low) >= 2))
        conditions.append((f"≥ 1 neutral patch with median 9–30 ({len(mid)})", len(mid) >= 1))
        ladder = {id(p) for p in black + low + mid}
        monotone = True
        for label in DARK:
            curve = [dict(s=p["raw"]["s_ev"], code=neutral_code(p), sigma=s_sigma(p))
                     for p in ok_patches(self.frames[label]) if id(p) in ladder] if label in self.frames else []
            if any(r["s"] is None for r in curve):
                monotone = False
                continue
            monotone &= not monotone_breaks(curve, lambda r: r["code"])
        conditions.append(("RAW signal monotone across those patches within each frame", monotone))
        chroma = [p for p in dark if not self.is_neutral(p) and 1 <= sum(m == 0 for m in p["jpeg"]["median"]) <= 2
                  and max(p["jpeg"]["median"]) >= 2]
        conditions.append((f"≥ 1 chromatic patch with one or two channel medians 0 and another ≥ 2 ({len(chroma)})",
                           len(chroma) >= 1))
        registered = not self.findings["registration_misses"]
        conditions.append(("Frame registration and mapping margins hold", registered))
        for text, held in conditions:
            self.out(f"- {'held' if held else '**failed**'}: {text}")
        self.out()
        usable = all(held for _, held in conditions)
        self.out("## Verdict")
        if not registered:
            self.out("**Reshoot: registration miss.** " + "; ".join(self.findings["registration_misses"]) + ".")
            return "reshoot"
        cap = self.findings.get("cap")
        b, c = self.findings["b"], self.findings["c"]
        if cap is not None and max(cap["median"]) >= 1 and not cap["raw_dark"]:
            self.out(f"**Reshoot the cap frame:** its JPEG median {cap['median']} is above code 0 and its RAW saw light "
                     "(the cap darkness test in A does not bound a light-like component below 1% of the darkest lit "
                     "neutral): a light leak, not a camera floor.")
            return "reshoot"
        reasons_fail = []
        if cap is not None and max(cap["median"]) >= 1:
            reasons_fail.append(f"cap frame median code {cap['median']} is ≥ 1 in a channel with a dark RAW")
        if b["plateau"]:
            reasons_fail.append("B plateaus at a positive code while RAW signal falls: " + "; ".join(b["plateau"]))
        # A camera with an output floor never meets the zero-fraction ladder condition, so the Fail
        # evidence is read once settings, the 0 EV frame and registration hold.
        if reasons_fail and settings_ok and unclipped:
            self.out("**Fail (of the black-preserving premise).** " + "; ".join(reasons_fail) +
                     ". The camera has an output floor; c(0) = 0 is wrong for it and the design goes back to the "
                     "camera-floor alternative." +
                     ("" if usable else " The near-black ladder conditions above are not required for this outcome."))
            return "fail"
        if not usable:
            self.out("**Reshoot (acquisition miss, not a stage result).**")
            for advice in self.reshoot_advice():
                self.out(f"- {advice}")
            return "reshoot"
        if b["comparisons"] == 0:
            self.out("**Add one frame:** cross-frame consistency is untested because no dark frame overlaps another "
                     "in RAW signal. Shoot one intermediate frame at about −5.5 EV (same settings, shutter only); "
                     "the readout uses it when present.")
            return "add-frame"
        needs = []
        if b["disagree"]:
            worst = max(abs(d) - t for r in b["disagree"] for d, t in r["channels"])
            needs.append(f"cross-frame overlap in B disagrees beyond 1 code + slope·σ_s ({len(b['disagree'])} "
                         f"comparisons, worst excess {worst:.2f} codes)")
        if c["near_floor"]:
            needs.append("all V1-infeasible patches sit within 1 code of the floor")
        if cap is not None and not cap["raw_dark"]:
            needs.append("the cap darkness test in A does not bound a light-like component below 1% of the darkest "
                         "lit neutral")
        if not b["monotone"]:
            needs.append("B is not monotone within a frame")
        if needs:
            self.out("**Needs the twelve-frame set.** " + "; ".join(needs) +
                     ". A single capture cannot separate the renderer from capture variation.")
            return "twelve"
        if cap is None:
            self.out("**No verdict:** the cap frame is missing, so the zero-light conditions are untested.")
            return "none"
        if not all(z >= 0.95 for z in cap["zero"]):
            self.out("**No verdict:** the cap frame is below 95% code 0 in a channel "
                     f"({fmt(cap['zero'], 3)}) with median 0; Pass requires ≥ 95%.")
            return "none"
        if not c["infeasible"]:
            self.out("**No V1 rejection:** usable and black-preserving at the cap frame, but no positive-signal patch "
                     "has all three channels below the V1 floor; V1's lower shoulder is not rejected by these frames.")
            return "none"
        self.out("**Pass.** V1's lower shoulder is rejected as a mean law on this camera, black-preserving output is "
                 "consistent with it, and B is the measured curve any replacement must reproduce. This does not adopt V2. "
                 "Any statement about the noise law still needs the twelve-frame set.")
        return "pass"

    def reshoot_advice(self):
        advice = []
        for label in ("-4", "-7"):
            frame = self.frames.get(label)
            if frame is None:
                advice.append(f"frame {label} is missing: shoot it")
                continue
            neutral = [p for p in ok_patches(frame) if self.is_neutral(p)]
            if neutral and all(zero_min(p) >= 0.95 for p in neutral):
                advice.append(f"frame {label}: every neutral patch is black; reshoot it 1–2 stops brighter")
            elif neutral and all(neutral_code(p) > 8 for p in neutral):
                advice.append(f"frame {label}: nothing near black (darkest neutral code "
                              f"{min(neutral_code(p) for p in neutral):.0f}); reshoot it darker")
        if self.findings["settings_wrong"]:
            advice.append("fix the settings listed above and reshoot the affected frames")
        if not advice:
            advice.append("the near-black ladder is incomplete; see the failed conditions above")
        return advice

    def colour_class(self, patch):
        if patch["id"] in self.neutral:
            return "neutral"
        chroma = patch.get("input_chroma")
        return "saturated" if chroma is not None and chroma >= SATURATED_MIN_INPUT_CHROMA else "chromatic"

    def section_f(self):
        colour = self.data.get("colour_renders") or {}
        single = colour.get("source") == f"frame {AUTO_FRAME}"
        subject = "the 0 EV Auto-WB frame" if single else "the 0 EV re-renders"
        self.out(f"## F. Colour scoring of {subject} (descriptive; the shadow verdict does not read it)")
        colour = self.data.get("colour_renders") or {}
        if not colour.get("available"):
            self.out("Unavailable: " + (colour.get("reason") or "no re-renders in the readout") + ".")
            self.out()
            return
        self.out(F_CAVEAT)
        self.out()
        definitions = colour["definitions"]
        for key in ("F", "T", "P", "P_sensitivity", "delta_e", "input_chroma"):
            self.out(f"- {key}: {definitions[key]}.")
        self.out(f"- Classes: neutral by the RAW-ratio rule above; otherwise saturated when the input chroma is at "
                 f"least {SATURATED_MIN_INPUT_CHROMA} (the lowest of the six ColorChecker saturated patches on the "
                 "in-sample X-T4 studio RAF), else chromatic.")
        self.out()
        rows = []
        for render in colour["renders"]:
            failed = [f"{s['name']} = {s['observed']} (expected {s['expected']})" for s in render["settings"]
                      if s["name"] != "image generation" and s["ok"] is not True]
            rows.append([render["family"], render["pins"].get("realization") or "–", render.get("firmware") or "–",
                         "yes" if render["scored"] else "**no**",
                         "; ".join(filter(None, [render.get("reason"), render.get("firmware_note")])),
                         "; ".join(failed)])
        self.out(table(["Render", "Realization", "Firmware", "Scored", "Reason", "Failed checks"], rows))
        self.out()
        scored = [r for r in colour["renders"] if r["scored"]]
        if not scored:
            self.out("No render could be scored.")
            self.out()
            return
        self.out(table(["Patch", "Input chroma M′", "Class"],
                       [[p["id"], fmt(p.get("input_chroma")), self.colour_class(p)] for p in scored[0]["patches"]]))
        self.out()

        def de(patches, key):
            return float(np.mean([p[key]["de"] for p in patches])) if patches else None

        def four(patches):
            return [de(patches, key) for key in ("F", "T", "P", "P_sensitivity")]

        def beats(patches, a, b):
            return sum(p[a]["de"] < p[b]["de"] for p in patches)

        def clean(render, cls):
            return [p for p in render["patches"] if not p["zero_channels"] and self.colour_class(p) == cls]

        rows, zero_rows = [], []
        for render in scored:
            family = render["family"]
            saturated, chromatic = clean(render, "saturated"), clean(render, "chromatic")
            margin = de(saturated, "P") - de(saturated, "F") if saturated else None
            reference = None if single else IN_SAMPLE_SATURATED.get(family)
            rows.append([family, len(saturated), fmt(four(saturated)), f"{beats(saturated, 'F', 'T')}/{len(saturated)}",
                         f"{fmt(margin)} ({fmt(reference[1] - reference[0]) if reference else '–'})",
                         len(chromatic), fmt(four(chromatic)), f"{beats(chromatic, 'F', 'T')}/{len(chromatic)}",
                         fmt(four(clean(render, "neutral"))[:3])])
            for patch in render["patches"]:
                for c in patch["zero_channels"]:
                    zero_rows.append([family, patch["id"], "RGB"[c], fmt(patch["observed"], 0)] + [
                        f"{patch[key]['codes'][c]:.0f} ({patch[key]['preclip'][c]:+.4f}), ΔE {patch[key]['de']:.2f}"
                        for key in ("F", "T", "P")])
        self.out("Mean ΔE F / T / P / P sRGB per render. \"F beats T\" counts patches where F's ΔE is lower. "
                 "P − F is the saturated margin here, with the in-sample margin in brackets (printed only: the two "
                 "captures differ in chart, patches and light).")
        self.out()
        self.out(table(["Render", "Saturated n", "Saturated F / T / P / P sRGB", "F beats T", "P − F (in-sample)",
                        "Chromatic n", "Chromatic F / T / P / P sRGB", "F beats T", "Neutrals F / T / P"], rows))
        self.out()
        if zero_rows:
            self.out("Camera-zero channels, outside every mean and count (code, pre-clip linear sRGB in brackets; "
                     "negative means below the floor):")
            self.out()
            self.out(table(["Render", "Patch", "Channel", "Observed", "F", "T", "P"], zero_rows))
            self.out()

        pooled = [p for r in scored for p in clean(r, "saturated")]
        with_saturated = [r for r in scored if clean(r, "saturated")]
        if not pooled:
            self.out("**No reading:** no saturated patch without a camera-zero channel in any scored render.")
            self.out()
            self.out(F_LIMITS)
            self.out()
            return
        thin = [f"{r['family']} {len(clean(r, 'saturated'))}" for r in scored
                if len(clean(r, "saturated")) < MIN_SATURATED_PER_RENDER]
        too_few = (f"inconclusive: too few saturated patches (fewer than {MIN_SATURATED_PER_RENDER} in "
                   f"{', '.join(thin)})") if thin else None
        if single:
            self.single_render_reading(scored[0], pooled, too_few, de, beats)
            return
        q1_wins = beats(pooled, "F", "T")
        q1_renders = sum(de(clean(r, "saturated"), "F") < de(clean(r, "saturated"), "T") for r in with_saturated)
        if too_few:
            q1 = too_few
        elif q1_wins >= Q1_PATCH_SHARE * len(pooled) and q1_renders >= Q1_RENDERS:
            q1 = "generalize"
        elif q1_wins < Q1_FAIL_SHARE * len(pooled):
            q1 = "do not generalize"
        else:
            q1 = "inconclusive"
        self.out(f"**Q1, do the colour layers generalize (F against T):** F beats T on {q1_wins} of {len(pooled)} "
                 f"saturated patch-renders (in-sample {IN_SAMPLE_Q1[0]} of {IN_SAMPLE_Q1[1]}) and has the lower "
                 f"saturated mean in {q1_renders} of {len(with_saturated)} renders. Rule: generalize at "
                 f"≥ {Q1_PATCH_SHARE} of patch-renders and ≥ {Q1_RENDERS} of nine renders; do not generalize below "
                 f"{Q1_FAIL_SHARE} of patch-renders. **Layers {q1}.**")
        self.out()
        eligible = [r for r in with_saturated if r["family"] not in DESATURATING]

        def q2_count(key):
            return sum(de(clean(r, "saturated"), key) <= de(clean(r, "saturated"), "F") for r in eligible)

        q2 = q2_count("P")
        q2_matches = q2 >= Q2_RENDERS
        excluded = [f"{r['family']} (P {fmt(de(clean(r, 'saturated'), 'P'))}, F {fmt(de(clean(r, 'saturated'), 'F'))})"
                    for r in with_saturated if r["family"] in DESATURATING]
        self.out(f"**Q2, is a per-channel base as good as the fitted layers (P against F):** P's saturated mean is at "
                 f"most F's in {q2} of {len(eligible)} non-desaturating renders (in-sample {IN_SAMPLE_Q2[0]} of "
                 f"{IN_SAMPLE_Q2[1]}; P in linear sRGB, sensitivity only: {q2_count('P_sensitivity')}). Rule: P matches "
                 f"at ≥ {Q2_RENDERS} of eight renders. **"
                 + (f"Q2 {too_few}" if too_few else f"P {'matches' if q2_matches else 'does not match'} the fitted "
                    "Look out of sample") + ".**"
                 + (f" Reported, outside Q2: {'; '.join(excluded)}." if excluded else ""))
        self.out()
        if too_few:
            reading = f"none; {too_few}."
        elif q1 == "generalize" and not q2_matches:
            reading = "the current forward law stands; P stays a diagnostic for the specific misses."
        elif q1 == "generalize":
            reading = "a per-channel base operator is worth a prototype."
        elif q1 == "do not generalize":
            p_wins = beats(pooled, "P", "T")
            closer = "P (per-channel tone)" if de(pooled, "P") < de(pooled, "T") else "T (tone and tint)"
            reading = (f"the prior centre matters on unseen colours. On the same saturated patch-renders P beats T on "
                       f"{p_wins} of {len(pooled)}, mean ΔE P {fmt(de(pooled, 'P'))} against T {fmt(de(pooled, 'T'))}: "
                       f"the closer centre is {closer}.")
        else:
            reading = "none; Q1 is inconclusive."
        self.out(f"**Reading:** {reading}")
        self.out()
        self.out(F_LIMITS)
        self.out()

    def single_render_reading(self, render, saturated, too_few, de, beats):
        """The architect's predeclared single-render reading (2026-12-11), with the trained-WB regime test."""
        n, wins = len(saturated), beats(saturated, "F", "T")
        if too_few:
            verdict = too_few
        elif wins >= Q1_PATCH_SHARE * n:
            verdict = "generalize"
        elif wins < Q1_FAIL_SHARE * n:
            verdict = "do not generalize"
        else:
            verdict = "inconclusive"
        body = render["pins"].get("body")
        wb = self.frames[AUTO_FRAME]["raw_file"]["as_shot_wb"]
        ln_r, ln_b = math.log(wb[0] / wb[1]), math.log(wb[2] / wb[1])
        box = TRAINED_WB.get(body)
        if box is None:
            regime = f"no trained white-balance range is embedded for {body}"
            in_regime = False
        else:
            (r_lo, r_hi), (b_lo, b_hi) = box
            m = TRAINED_WB_MARGIN
            in_regime = r_lo - m < ln_r < r_hi + m and b_lo - m < ln_b < b_hi + m
            regime = (f"as-shot ln(r/g) {ln_r:.4f}, ln(b/g) {ln_b:.4f}; trained box ln(r/g) [{r_lo}, {r_hi}], "
                      f"ln(b/g) [{b_lo}, {b_hi}]; with the {m} margin [{r_lo - m:.4f}, {r_hi + m:.4f}] and "
                      f"[{b_lo - m:.4f}, {b_hi + m:.4f}]: **{'inside' if in_regime else 'outside'}**")
        self.out(f"**Single-render reading ({body}, {render['family']}):** F beats T on {wins} of {n} saturated "
                 f"patches (mean ΔE F {fmt(de(saturated, 'F'))}, T {fmt(de(saturated, 'T'))}). Printed with no rule: "
                 f"P {fmt(de(saturated, 'P'))} (P sRGB {fmt(de(saturated, 'P_sensitivity'))}), P beats F on "
                 f"{beats(saturated, 'P', 'F')} and T on {beats(saturated, 'P', 'T')}. Rule: generalize at "
                 f"≥ {Q1_PATCH_SHARE} of saturated patches, do not generalize below {Q1_FAIL_SHARE}, at least "
                 f"{MIN_SATURATED_PER_RENDER} saturated patches.")
        self.out()
        self.out(f"White-balance regime of the colour frame: {regime}.")
        self.out()
        firmware_note = render.get("firmware_note")
        if firmware_note and not render.get("firmware_equivalence"):
            self.out(f"**Reading: descriptive only: {firmware_note}.** The counts above stand as measurements of "
                     "that mismatch.")
        elif in_regime:
            self.out(f"**Reading: layers {verdict} on {body.split('/')[-1].upper()} {render['family'].capitalize()}"
                     f"{f' ({firmware_note})' if firmware_note else ''}.**")
        else:
            self.out("**Reading: outside the trained white-balance range: descriptive only.**")
        self.out()
        self.out(SINGLE_RENDER_LIMITS)
        self.out()

    def section_g(self):
        self.out("## G. White-balance offset look (descriptive; the shadow verdict does not read it)")
        look = self.data.get("wb_offset_look") or {}
        if not look.get("available"):
            self.out("Unavailable: " + (look.get("reason") or "not in the readout") + ".")
            self.out()
            return
        self.out(G_CAVEAT)
        self.out()
        fitted = {entry["mode"]: (entry["r"], entry["b"]) for entry in look["fitted"]}
        rows = []
        multipliers = {}
        for entry in look["frames"]:
            wb = entry["as_shot_wb"]
            multipliers[entry["label"]] = wb
            fit = entry["fit"]
            mode = entry.get("wb_mode") or "–"
            pinned = fitted.get(mode)
            if "error" in fit:
                rows.append([entry["label"], mode, f"{wb[0] / wb[1]:.4f} / {wb[2] / wb[1]:.4f}", "–", "–", "–",
                             "; ".join(filter(None, [fit["error"], entry.get("firmware_note")]))])
                continue
            note = (f"fitted {mode} offset {pinned[0]:+.3f} / {pinned[1]:+.3f}" if pinned
                    else f"no fitted {mode} offset: an estimate of one")
            rows.append([entry["label"], mode, f"{wb[0] / wb[1]:.4f} / {wb[2] / wb[1]:.4f}",
                         f"{fit['gains'][0]:+.4f} / {fit['gains'][1]:+.4f}",
                         f"{fit['rms_before']:.2f} → {fit['rms_after']:.2f}", fit["patches"],
                         "; ".join(filter(None, [note + ("" if fit.get("converged") else "; did not converge"),
                                                 entry.get("firmware_note")]))])
        self.out(table(["Frame", "WB", "As-shot r/g / b/g", "Gains ln r / ln b", "Grey a′b′ RMS before → after",
                        "Grey patches", "Compare"], rows))
        self.out()
        if "0" in multipliers and AUTO_FRAME in multipliers:
            c, a = multipliers["0"], multipliers[AUTO_FRAME]
            self.out(f"Auto's scene choice, not the offset: ln(Custom/Auto) of the as-shot multipliers, r/g "
                     f"{math.log((c[0] / c[1]) / (a[0] / a[1])):+.4f}, b/g {math.log((c[2] / c[1]) / (a[2] / a[1])):+.4f}.")
            self.out()

    def shadow_verdict(self):
        """Settings through C and the verdict only, for a sensitivity run; D, E, F and G are skipped."""
        self.settings()
        self.neutrality()
        self.registration()
        self.section_a()
        self.section_b()
        self.section_c()
        return self.verdict()

    def run(self, colour_only=False):
        self.out("# Dark-chart readout" + (" (colour only)" if colour_only else ""))
        self.out()
        self.settings()
        self.neutrality()
        self.registration()
        if colour_only:
            self.out("Shadow sections A–E and the stage verdict are not run in colour-only mode.")
            self.out()
            verdict = "colour-only"
        else:
            self.section_a()
            self.section_b()
            self.section_c()
            self.section_d()
            self.section_e()
            verdict = self.verdict()
            self.out()
        for name, section in (("F", self.section_f), ("G", self.section_g)):
            try:
                section()
            except (KeyError, TypeError, ValueError, IndexError, ZeroDivisionError) as error:
                self.out(f"Section {name} could not be read ({type(error).__name__}: {error}); the verdict above "
                         "does not depend on it.")
                self.out()
        return "\n".join(self.lines) + "\n", verdict


def lightness_code(codes, space):
    linear = decode(np.asarray(codes, float) / 255.0, space)
    return float(255.0 * encode(float(LUMA @ linear), space))


def e_inputs(frame, is_neutral):
    """Patches with any channel median <= 8, plus two neutral mid-tone controls (median 100-160)."""
    if frame is None:
        return []
    chosen = [p for p in ok_patches(frame) if min(p["jpeg"]["median"]) <= 8]
    controls = [p for p in ok_patches(frame) if is_neutral(p) and p not in chosen
                and 100 <= neutral_code(p) <= 160][:2]
    out = []
    for patch in chosen + controls:
        pixels = np.frombuffer(base64.b64decode(patch["jpeg"]["triplets_b64"]), dtype=np.uint8).reshape(-1, 3)
        codes, counts = np.unique(pixels.astype(int), axis=0, return_counts=True)
        black = (pixels == 0).sum(axis=1)
        out.append(dict(id=patch["id"], codes=codes, counts=counts, n=len(pixels),
                        start=pixels.mean(axis=0), all_zero=float(np.mean(black == 3)),
                        partial_zero=float(np.mean((black > 0) & (black < 3)))))
    return out


def patch_nll(reference, model, nu, theta, mu, patch, q=10):
    lo, hi = reference.bounds(patch["codes"], np.broadcast_to(mu, patch["codes"].shape), "sRGB", model)
    d, R = reference.shape(theta, patch["codes"])
    p = reference.rectangle(lo, hi, d, R, nu, q)
    if not np.all(p > 0):
        return 1e90
    return -float(np.dot(patch["counts"], np.log(p)))


def fit_shared(reference, model, nu, patches):
    """Shared per-channel scale and correlation, free location per patch; NLL per pixel."""
    n = sum(p["n"] for p in patches)
    x0 = np.r_[np.zeros(6), np.concatenate([p["start"] for p in patches])]

    def objective(x):
        theta = x[:6]
        return sum(patch_nll(reference, model, nu, theta, x[6 + 3 * i:9 + 3 * i], p)
                   for i, p in enumerate(patches)) / n

    limits = [(-5, 3)] * 3 + [(-1.5, 1.5)] * 3 + [(-60, 300)] * (3 * len(patches))
    opt = minimize(objective, x0, jac="3-point", method="L-BFGS-B", bounds=limits,
                   options={"ftol": 2e-7, "gtol": 2e-5, "maxiter": 200})
    return opt.x[:6], [opt.x[6 + 3 * i:9 + 3 * i] for i in range(len(patches))], float(opt.fun)


def fit_location(reference, model, nu, theta, patch):
    opt = minimize(lambda mu: patch_nll(reference, model, nu, theta, mu, patch, q=24), patch["start"],
                   jac="3-point", method="L-BFGS-B", bounds=[(-60, 300)] * 3,
                   options={"ftol": 1e-9, "gtol": 1e-6, "maxiter": 200})
    return opt.x, float(opt.fun)


def zero_masses(reference, model, nu, theta, mu):
    """Predicted all-zero and partial-zero mass at location mu, as in reference.frequencies."""
    mean = np.asarray(mu, float)[None, :]
    d, R = reference.shape(theta, mean)
    threshold = reference.bounds(np.zeros_like(mean), mean, "sRGB", model)[1]
    mass = []
    for mask in range(8):
        black = np.array([(mask >> i) & 1 for i in range(3)], bool)
        lo = np.where(black, -np.inf, threshold)
        hi = np.where(black, threshold, np.inf)
        mass.append(float(reference.rectangle(lo, hi, d, R, nu, 36)[0]))
    return mass[7], sum(mass[1:7])


def shadow_summary(report, verdict):
    """The figures the black-level sensitivity compares: verdict, C's totals per floor, overlap disagreements."""
    b, c = report.findings["b"], report.findings["c"]
    return dict(verdict=verdict, totals=c["totals"], comparisons=b["comparisons"], disagree=len(b["disagree"]))


def sensitivity_section(reference, runs):
    """Markdown comparing the reported readout with readouts whose lit-frame black was shifted."""
    lines = ["## Sensitivity of the cap black (architect, 2026-12-11)", "",
             "Each run shifts the lit frames' black level and reruns B, the overlap test, C and the verdict. The "
             "verdict stands unconditionally only if none of the verdict, C's totals and the overlap result moves.", ""]
    header = ["Run", "Verdict", "C totals"] + ["Overlap comparisons / disagree"]
    rows = [["as reported", reference["verdict"], fmt_totals(reference["totals"]),
             f"{reference['comparisons']} / {reference['disagree']}"]]
    moved = []
    for label, run in runs:
        rows.append([label, run["verdict"], fmt_totals(run["totals"]), f"{run['comparisons']} / {run['disagree']}"])
        changes = [name for name, key in (("the verdict", "verdict"), ("C's totals", "totals"),
                                           ("the overlap result", "disagree")) if run[key] != reference[key]]
        if changes:
            moved.append(f"{label} moves {', '.join(changes)}")
    lines.append(table(header, rows))
    lines.append("")
    verdict = reference["verdict"].capitalize()
    if moved:
        lines.append(f"**{verdict} is conditional:** " + "; ".join(moved) + ".")
    else:
        lines.append(f"**{verdict}, unchanged for " + "; ".join(label for label, _ in runs) + ".**")
    lines.append("")
    return "\n".join(lines) + "\n"


def fmt_totals(totals):
    return ", ".join(f"{name}: {n}" for name, n in totals.items())


def main(argv):
    colour_only = "--colour-only" in argv
    argv = [a for a in argv if a != "--colour-only"]
    runs = []
    while "--sensitivity" in argv:
        at = argv.index("--sensitivity")
        label, _, path = argv[at + 1].partition("=")
        runs.append((label, path))
        del argv[at:at + 2]
    if len(argv) != 3 or (runs and colour_only):
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    try:
        report = Report(load(argv[1]))
        text, verdict = report.run(colour_only)
        if runs:
            summaries = []
            for label, path in runs:
                shifted = Report(load(path))
                summaries.append((label, shadow_summary(shifted, shifted.shadow_verdict())))
            text += "\n" + sensitivity_section(shadow_summary(report, verdict), summaries)
    except ReadoutError as error:
        print(f"readout error: {error}", file=sys.stderr)
        return 1
    Path(argv[2]).parent.mkdir(parents=True, exist_ok=True)
    Path(argv[2]).write_text(text)
    print(text)
    print(f"verdict: {verdict}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
