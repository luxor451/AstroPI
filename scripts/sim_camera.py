#!/usr/bin/env python3
"""Simulated DSLR for AstroPI sim mode (ASTROPI_SIM=1).

Renders what a camera pointing at (RA, Dec) would record, using real sky-survey
pixels fetched from the CDS hips2fits service (DSS2 colour by default), and writes
it as a DNG: a 16-bit RGGB Bayer mosaic plus a full-size embedded JPEG preview,
laid out like a Canon CR3. The rest of the backend reads it with rawpy exactly as
it reads a real RAW, so preview, plate solving, FITS/TIFF conversion and the
gallery run unchanged.

Usage:
  sim_camera.py --ra DEG --dec DEG --scale ARCSEC_PER_PX --out FILE.dng
                [--width 3000] [--height 2000] [--rotation DEG]
                [--exposure S] [--iso N] [--hips CDS/P/DSS2/color]
                [--cache DIR] [--trail-px 0]

RA/Dec are ICRS (J2000) degrees of the frame centre. Prints one JSON line on
stdout: {"success": true, "path": ..., "cache_hit": ..., "fov_deg": ...} or
{"success": false, "error": ...}.
"""

import argparse
import hashlib
import io
import json
import os
import struct
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

import numpy as np
from PIL import Image

HIPS2FITS_URL = os.environ.get(
    "ASTROPI_SIM_HIPS2FITS_URL",
    "https://alasky.cds.unistra.fr/hips-image-services/hips2fits",
)
BLACK_LEVEL = 2048
WHITE_LEVEL = 16383
# Raw channel sensitivities (green-dominant, like a real Bayer sensor). The DNG's
# AsShotNeutral carries the same values so a white-balanced decode is neutral.
CHANNEL_GAIN = (0.55, 1.0, 0.70)
# Exposure that maps the survey's brightest pixels to near full well.
REF_EXPOSURE_ISO = 5.0 * 1600.0


# hips2fits gets slow for big cutouts (3000 px can take > 90 s). Fetch at most
# this many pixels on the long side and upscale locally: same field and pixel
# scale, slightly softer stars. ASTROPI_SIM_FETCH_MAX=0 fetches full size.
FETCH_MAX = int(os.environ.get("ASTROPI_SIM_FETCH_MAX", "1200") or 0)
FETCH_TIMEOUT_S = float(os.environ.get("ASTROPI_SIM_FETCH_TIMEOUT", "120"))


def fetch_cutout(ra, dec, width, height, fov_deg, rotation, hips, cache_dir):
    """Return an RGB uint8 array (H, W, 3) from hips2fits, cached on disk."""
    k = min(1.0, FETCH_MAX / max(width, height)) if FETCH_MAX > 0 else 1.0
    fw, fh = max(1, round(width * k)), max(1, round(height * k))
    params = {
        "hips": hips,
        "width": fw,
        "height": fh,
        "fov": f"{fov_deg:.6f}",
        "projection": "TAN",
        "coordsys": "icrs",
        "rotation_angle": f"{rotation:.4f}",
        "ra": f"{ra:.6f}",
        "dec": f"{dec:.6f}",
        "format": "png",
    }
    url = HIPS2FITS_URL + "?" + urllib.parse.urlencode(params)
    cache_file = None
    if cache_dir:
        cache_dir = Path(cache_dir)
        cache_dir.mkdir(parents=True, exist_ok=True)
        cache_file = cache_dir / (hashlib.sha1(url.encode()).hexdigest() + ".png")
        if cache_file.exists():
            return _to_size(Image.open(cache_file).convert("RGB"), width, height), True

    req = urllib.request.Request(url, headers={"User-Agent": "AstroPI-sim/1.0"})
    with urllib.request.urlopen(req, timeout=FETCH_TIMEOUT_S) as resp:
        data = resp.read()
    img = Image.open(io.BytesIO(data)).convert("RGB")
    if cache_file is not None:
        tmp = cache_file.with_suffix(".tmp")
        tmp.write_bytes(data)
        tmp.replace(cache_file)
    return _to_size(img, width, height), False


def _to_size(img, width, height):
    if img.size != (width, height):
        img = img.resize((width, height), Image.BICUBIC)
    return np.array(img)


def render_raw(rgb8, exposure, iso, trail_px, rng):
    """Survey RGB → linear electrons-ish → noisy 14-bit RGGB mosaic (uint16)."""
    lin = (rgb8.astype(np.float32) / 255.0) ** 2.2          # undo the survey stretch
    if trail_px > 0:                                         # mount not tracking
        k = int(round(trail_px))
        lin = np.mean([np.roll(lin, i, axis=1) for i in range(k + 1)], axis=0)

    gain = exposure * iso / REF_EXPOSURE_ISO
    full = WHITE_LEVEL - BLACK_LEVEL
    sky = 60.0 * gain                                        # sky glow pedestal (ADU)
    h, w, _ = lin.shape
    h -= h % 2
    w -= w % 2
    lin = lin[:h, :w]

    mosaic = np.empty((h, w), dtype=np.float32)
    r, g, b = (lin[..., i] * CHANNEL_GAIN[i] for i in range(3))
    mosaic[0::2, 0::2] = r[0::2, 0::2]
    mosaic[0::2, 1::2] = g[0::2, 1::2]
    mosaic[1::2, 0::2] = g[1::2, 0::2]
    mosaic[1::2, 1::2] = b[1::2, 1::2]

    signal = mosaic * full * gain + sky
    # Shot noise (ISO raises ADU per electron) + read noise.
    adu_per_e = max(iso / 1600.0, 0.05)
    sigma = np.sqrt(np.maximum(signal, 0.0) * adu_per_e + 4.0 ** 2)
    noisy = signal + rng.standard_normal(signal.shape, dtype=np.float32) * sigma
    return np.clip(noisy + BLACK_LEVEL, 0, WHITE_LEVEL).astype(np.uint16)


def preview_jpeg(raw16):
    """Camera-style embedded JPEG: quick debayer (2×2 superpixel), WB, gamma."""
    f = (raw16.astype(np.float32) - BLACK_LEVEL) / (WHITE_LEVEL - BLACK_LEVEL)
    r = f[0::2, 0::2] / CHANNEL_GAIN[0]
    g = (f[0::2, 1::2] + f[1::2, 0::2]) * 0.5 / CHANNEL_GAIN[1]
    b = f[1::2, 1::2] / CHANNEL_GAIN[2]
    rgb = np.clip(np.stack([r, g, b], axis=-1), 0.0, 1.0) ** (1 / 2.2)
    img = Image.fromarray((rgb * 255).astype(np.uint8))
    img = img.resize((raw16.shape[1], raw16.shape[0]), Image.BILINEAR)
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=90)
    return buf.getvalue(), img.size


# ── Minimal DNG writer ────────────────────────────────────────────────────────
BYTE, ASCII, SHORT, LONG, RATIONAL, SRATIONAL = 1, 2, 3, 4, 5, 10
_TYPE_FMT = {BYTE: "B", ASCII: "c", SHORT: "H", LONG: "I", RATIONAL: "II", SRATIONAL: "ii"}
_TYPE_SIZE = {BYTE: 1, ASCII: 1, SHORT: 2, LONG: 4, RATIONAL: 8, SRATIONAL: 8}


def _rat(x, signed=False):
    den = 10000
    return (int(round(x * den)), den)


class _Ifd:
    def __init__(self):
        self.entries = {}

    def add(self, tag, typ, values):
        if typ == ASCII:
            values = list(values.encode("ascii") + b"\0")
        elif not isinstance(values, (list, tuple)):
            values = [values]
        self.entries[tag] = (typ, list(values))


def _pack_values(typ, values):
    if typ == ASCII:
        return bytes(values)
    if typ in (RATIONAL, SRATIONAL):
        fmt = "<" + ("II" if typ == RATIONAL else "ii") * len(values)
        flat = [v for pair in values for v in pair]
        return struct.pack(fmt, *flat)
    return struct.pack("<" + _TYPE_FMT[typ] * len(values), *values)


def _ifd_size(ifd):
    return 2 + 12 * len(ifd.entries) + 4


def _write_ifd(ifd, offset, next_ifd):
    """Serialise an IFD at `offset`; returns (ifd_bytes, overflow_bytes)."""
    tags = sorted(ifd.entries)
    overflow = b""
    overflow_start = offset + _ifd_size(ifd)
    out = struct.pack("<H", len(tags))
    for tag in tags:
        typ, values = ifd.entries[tag]
        payload = _pack_values(typ, values)
        count = len(values)
        if len(payload) <= 4:
            out += struct.pack("<HHI", tag, typ, count) + payload.ljust(4, b"\0")
        else:
            if len(overflow) % 2:
                overflow += b"\0"
            out += struct.pack("<HHII", tag, typ, count, overflow_start + len(overflow))
            overflow += payload
    out += struct.pack("<I", next_ifd)
    return out, overflow


def write_dng(path, raw16, jpeg_bytes, jpeg_size, model, exposure, iso):
    h, w = raw16.shape
    raw_bytes = raw16.astype("<u2").tobytes()
    jw, jh = jpeg_size

    ifd0 = _Ifd()                                   # IFD0: full-size JPEG preview
    ifd0.add(254, LONG, 1)
    ifd0.add(256, LONG, jw)
    ifd0.add(257, LONG, jh)
    ifd0.add(258, SHORT, [8, 8, 8])
    ifd0.add(259, SHORT, 7)                         # JPEG
    ifd0.add(262, SHORT, 6)                         # YCbCr
    ifd0.add(271, ASCII, "AstroPI")
    ifd0.add(272, ASCII, model)
    ifd0.add(273, LONG, 0)                          # patched below
    ifd0.add(274, SHORT, 1)
    ifd0.add(277, SHORT, 3)
    ifd0.add(278, LONG, jh)
    ifd0.add(279, LONG, len(jpeg_bytes))
    ifd0.add(284, SHORT, 1)
    ifd0.add(305, ASCII, "AstroPI sim_camera.py")
    ifd0.add(330, LONG, 0)                          # SubIFDs → raw IFD, patched below
    ifd0.add(33434, RATIONAL, [_rat(exposure)])     # ExposureTime
    ifd0.add(34855, SHORT, min(int(iso), 65535))    # ISOSpeedRatings
    ifd0.add(50706, BYTE, [1, 4, 0, 0])             # DNGVersion
    ifd0.add(50707, BYTE, [1, 1, 0, 0])             # DNGBackwardVersion
    ifd0.add(50708, ASCII, model)                   # UniqueCameraModel
    # XYZ(D65) → camera: inverse sRGB matrix, so the camera space is linear sRGB.
    cm = [3.2406, -1.5372, -0.4986, -0.9689, 1.8758, 0.0415, 0.0557, -0.2040, 1.0570]
    ifd0.add(50721, SRATIONAL, [_rat(v) for v in cm])
    ifd0.add(50728, RATIONAL, [_rat(v) for v in CHANNEL_GAIN])  # AsShotNeutral
    ifd0.add(50778, SHORT, 21)                      # CalibrationIlluminant1 = D65

    raw = _Ifd()                                    # SubIFD: the CFA data
    raw.add(254, LONG, 0)
    raw.add(256, LONG, w)
    raw.add(257, LONG, h)
    raw.add(258, SHORT, 16)
    raw.add(259, SHORT, 1)
    raw.add(262, SHORT, 32803)                      # CFA
    raw.add(273, LONG, 0)                           # patched below
    raw.add(277, SHORT, 1)
    raw.add(278, LONG, h)
    raw.add(279, LONG, len(raw_bytes))
    raw.add(284, SHORT, 1)
    raw.add(33421, SHORT, [2, 2])                   # CFARepeatPatternDim
    raw.add(33422, BYTE, [0, 1, 1, 2])              # CFAPattern RGGB
    raw.add(50710, BYTE, [0, 1, 2])                 # CFAPlaneColor
    raw.add(50711, SHORT, 1)                        # CFALayout rectangular
    raw.add(50714, LONG, BLACK_LEVEL)
    raw.add(50717, LONG, WHITE_LEVEL)

    # Layout: header | IFD0+overflow | rawIFD+overflow | JPEG | raw pixels.
    # Overflow sizes do not depend on the offsets being patched, so lay out once
    # with placeholder offsets, then again with the real ones.
    def layout():
        off0 = 8
        b0, o0 = _write_ifd(ifd0, off0, 0)
        off1 = off0 + len(b0) + len(o0)
        off1 += off1 % 2
        b1, o1 = _write_ifd(raw, off1, 0)
        jpeg_off = off1 + len(b1) + len(o1)
        jpeg_off += jpeg_off % 2
        raw_off = jpeg_off + len(jpeg_bytes)
        raw_off += raw_off % 2
        return off0, off1, jpeg_off, raw_off

    _, off1, jpeg_off, raw_off = layout()
    ifd0.add(330, LONG, off1)
    ifd0.add(273, LONG, jpeg_off)
    raw.add(273, LONG, raw_off)
    off0, off1b, jpeg_off_b, raw_off_b = layout()
    assert (off1b, jpeg_off_b, raw_off_b) == (off1, jpeg_off, raw_off)

    b0, o0 = _write_ifd(ifd0, off0, 0)
    b1, o1 = _write_ifd(raw, off1, 0)
    tmp = Path(str(path) + ".part")
    with open(tmp, "wb") as f:
        f.write(b"II*\0" + struct.pack("<I", off0))
        f.write(b0 + o0)
        f.write(b"\0" * (off1 - f.tell()))
        f.write(b1 + o1)
        f.write(b"\0" * (jpeg_off - f.tell()))
        f.write(jpeg_bytes)
        f.write(b"\0" * (raw_off - f.tell()))
        f.write(raw_bytes)
    tmp.replace(path)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ra", type=float, required=True, help="frame centre RA, ICRS degrees")
    ap.add_argument("--dec", type=float, required=True, help="frame centre Dec, ICRS degrees")
    ap.add_argument("--scale", type=float, required=True, help="arcsec per sensor pixel")
    ap.add_argument("--out", required=True)
    ap.add_argument("--width", type=int, default=3000)
    ap.add_argument("--height", type=int, default=2000)
    ap.add_argument("--rotation", type=float, default=0.0, help="camera angle, degrees")
    ap.add_argument("--exposure", type=float, default=5.0)
    ap.add_argument("--iso", type=int, default=1600)
    ap.add_argument("--hips", default="CDS/P/DSS2/color")
    ap.add_argument("--cache", default=str(Path.home() / ".cache" / "astropi-sim"))
    ap.add_argument("--trail-px", type=float, default=0.0, help="star trail length (untracked mount)")
    ap.add_argument("--model", default="AstroPI Simulated DSLR")
    ap.add_argument("--seed", type=int, default=None)
    a = ap.parse_args()

    t0 = time.perf_counter()
    try:
        fov = max(a.width, a.height) * a.scale / 3600.0
        rgb, hit = fetch_cutout(a.ra % 360.0, a.dec, a.width, a.height, fov,
                                a.rotation, a.hips, a.cache)
        t_fetch = time.perf_counter() - t0
        rng = np.random.default_rng(a.seed)
        raw16 = render_raw(rgb, a.exposure, a.iso, a.trail_px, rng)
        jpeg, jsize = preview_jpeg(raw16)
        write_dng(a.out, raw16, jpeg, jsize, a.model, a.exposure, a.iso)
    except Exception as e:  # noqa: BLE001 — report every failure as JSON to Rust
        print(json.dumps({"success": False, "error": f"{type(e).__name__}: {e}"}))
        sys.exit(1)
    print(json.dumps({
        "success": True, "path": str(a.out), "cache_hit": hit,
        "fov_deg": round(fov, 4), "fetch_s": round(t_fetch, 2),
        "total_s": round(time.perf_counter() - t0, 2),
    }))


if __name__ == "__main__":
    main()
