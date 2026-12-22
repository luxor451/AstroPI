#!/usr/bin/env python3
"""Live stacking of Light frames during a sequence (driven by src/live_stack.rs).

Usage:
  live_stack.py add  <state_dir> <frame.fits> [<frame.fits> ...]
  live_stack.py save <state_dir> <output.fits>

`add` aligns each frame on the first one and adds it to the running stack kept in
<state_dir>/state.npz, then renders <state_dir>/preview.jpg. Each call prints one JSON
line. The state belongs on tmpfs: it is rewritten in full on every call.

The stack is a working picture, not a replacement for stacking the Lights in Siril:
colour frames are binned 2x2 instead of debayered, and no dark or flat is applied.
"""

import json
import os
import sys
from pathlib import Path

import numpy as np

import raw_tools

MAX_MONO_PIXELS = 16_000_000   # larger mono frames are binned 2x2 (memory on the 4 GB box)
MAX_STARS = 150
TRIANGLE_STARS = 30
MIN_REF_STARS = 10
MIN_MATCHES = 6
MIN_OVERLAP = 0.5
MIN_FLUX_RATIO = 0.4           # below this share of the reference's star flux: clouds
RESTART_AFTER = 3              # unmatched frames in a row that condemn a young reference
PREVIEW_MAX_PX = 1920


class Rejected(Exception):
    """The frame is readable but does not belong in the stack."""


# ── Frame loading ─────────────────────────────────────────────────────────────

def _bin2(a: np.ndarray) -> np.ndarray:
    h, w = a.shape[0] // 2 * 2, a.shape[1] // 2 * 2
    a = a[:h, :w]
    return (a[0::2, 0::2] + a[0::2, 1::2] + a[1::2, 0::2] + a[1::2, 1::2]) * 0.25


def load_frame(path: str):
    """Return (planes (C, H, W) float32, header, binning)."""
    data, kw = raw_tools._read_fits(path)
    pedestal = float(kw.get('PEDESTAL', 0) or 0)
    pattern = str(kw.get('BAYERPAT', '')).strip().upper()
    if data.ndim == 3:
        planes, binning = np.moveaxis(data, 2, 0).astype(np.float32), 1
    elif pattern in ('RGGB', 'BGGR', 'GRBG', 'GBRG'):
        rgb = raw_tools._debayer_2x2(data, pattern)
        planes, binning = np.moveaxis(rgb, 2, 0).astype(np.float32), 2
    elif data.size > MAX_MONO_PIXELS:
        planes, binning = _bin2(data)[None], 2
    else:
        planes, binning = data[None], 1
    planes = np.ascontiguousarray(planes) - np.float32(pedestal)
    for p in planes:
        _remove_hot_pixels(p)
    return planes, kw, binning


def _sky(a: np.ndarray):
    """(median, noise sigma) of a plane, measured on a subsample."""
    s = a[::4, ::4]
    med = float(np.median(s))
    return med, max(1.4826 * float(np.median(np.abs(s - med))), 1e-3)


def _remove_hot_pixels(p: np.ndarray) -> None:
    """Replace, in place, pixels that stand far above all four neighbours.

    Hot pixels stay put on the sensor, so left in they would both streak through a
    dithered stack and pull the alignment towards "no shift".
    """
    med, sigma = _sky(p)
    c = p[1:-1, 1:-1]
    around = np.maximum(np.maximum(p[:-2, 1:-1], p[2:, 1:-1]), np.maximum(p[1:-1, :-2], p[1:-1, 2:]))
    # A star always spills into its neighbours; a hot pixel does not.
    hot = (c - med > 8 * sigma) & (around - med < 0.15 * (c - med))
    c[hot] = around[hot]


# ── Alignment ─────────────────────────────────────────────────────────────────

def find_stars(lum: np.ndarray) -> np.ndarray:
    """Stars as rows (x, y, flux), brightest first."""
    from scipy.ndimage import label, uniform_filter

    clipped = np.minimum(lum, np.percentile(lum[::4, ::4], 99.0))
    sub = lum - uniform_filter(clipped, size=max(15, min(lum.shape) // 16))
    smooth = uniform_filter(sub, size=3)
    med, sigma = _sky(smooth)
    labels, n = label(smooth > med + 6 * sigma)
    if n == 0:
        return np.empty((0, 3))
    ys, xs = np.nonzero(labels)
    ids = labels[ys, xs]
    v = np.maximum(sub[ys, xs], 0) + 1e-6
    area = np.bincount(ids, minlength=n + 1)[1:]
    flux = np.bincount(ids, v, n + 1)[1:]
    x = np.bincount(ids, v * xs, n + 1)[1:] / flux
    y = np.bincount(ids, v * ys, n + 1)[1:] / flux
    # Smaller is noise, larger is a nebula, a galaxy or a satellite trail.
    ok = (area >= 5) & (area <= 600)
    stars = np.stack([x, y, flux], axis=1)[ok]
    return stars[np.argsort(-stars[:, 2])][:MAX_STARS]


def _triangles(xy: np.ndarray):
    """(side lengths longest first, vertex indices opposite those sides, handedness)."""
    from itertools import combinations

    idx = np.array(list(combinations(range(len(xy)), 3)), dtype=int).reshape(-1, 3)
    p = xy[idx]
    sides = np.stack([np.hypot(*(p[:, (k + 1) % 3] - p[:, (k + 2) % 3]).T) for k in range(3)], axis=1)
    order = np.argsort(-sides, axis=1)
    sides = np.take_along_axis(sides, order, axis=1)
    idx = np.take_along_axis(idx, order, axis=1)
    # Near-equal sides would make the vertex order a coin toss.
    ok = (sides[:, 2] > 15) & (sides[:, 0] - sides[:, 1] > 4) & (sides[:, 1] - sides[:, 2] > 4)
    sides, idx = sides[ok], idx[ok]
    a, b = xy[idx[:, 1]] - xy[idx[:, 0]], xy[idx[:, 2]] - xy[idx[:, 0]]
    return sides, idx, np.sign(a[:, 0] * b[:, 1] - a[:, 1] * b[:, 0])


def _fit(src: np.ndarray, dst: np.ndarray):
    """Least-squares similarity src → dst, as complex (a, b): z' = a·z + b."""
    zs, zd = src[:, 0] + 1j * src[:, 1], dst[:, 0] + 1j * dst[:, 1]
    ms, md = zs.mean(), zd.mean()
    a = np.sum((zd - md) * np.conj(zs - ms)) / max(np.sum(np.abs(zs - ms) ** 2), 1e-9)
    return a, md - a * ms


def _apply(t, xy: np.ndarray) -> np.ndarray:
    z = t[0] * (xy[:, 0] + 1j * xy[:, 1]) + t[1]
    return np.stack([z.real, z.imag], axis=1)


def match_stars(stars: np.ndarray, ref: np.ndarray):
    """Transform frame → reference and the matched index pairs, or None.

    Compares star triangles, so any shift or rotation is found, including the half turn
    of a meridian flip. The optics do not change, so side lengths match as they are.
    """
    from scipy.spatial import cKDTree

    if len(stars) < MIN_MATCHES or len(ref) < MIN_MATCHES:
        return None
    xy, rxy = stars[:, :2], ref[:, :2]
    s_sides, s_idx, s_hand = _triangles(xy[:TRIANGLE_STARS])
    r_sides, r_idx, r_hand = _triangles(rxy[:TRIANGLE_STARS])
    if len(s_sides) == 0 or len(r_sides) == 0:
        return None
    dist, near = cKDTree(r_sides).query(s_sides, k=min(3, len(r_sides)), distance_upper_bound=4.0)
    dist, near = dist.reshape(len(s_sides), -1), near.reshape(len(s_sides), -1)
    pairs = [(d, i, j) for i in range(len(s_sides)) for d, j in zip(dist[i], near[i])
             if np.isfinite(d) and s_hand[i] == r_hand[j]]
    pairs.sort()

    tree = cKDTree(rxy)

    def inliers(t, tol):
        d, j = tree.query(_apply(t, xy), distance_upper_bound=tol)
        i = np.flatnonzero(np.isfinite(d))
        # One frame star per reference star: keep the closest.
        i = i[np.argsort(d[i])]
        _, first = np.unique(j[i], return_index=True)
        i = i[first]
        return i, j[i]

    best = None
    enough = 0.6 * min(len(xy), len(rxy))
    for _, i, j in pairs[:600]:
        t = _fit(xy[s_idx[i]], rxy[r_idx[j]])
        if abs(abs(t[0]) - 1) > 0.02:
            continue
        m = inliers(t, 4.0)
        if best is None or len(m[0]) > len(best[1][0]):
            best = (t, m)
            if len(m[0]) >= enough:
                break
    if best is None or len(best[1][0]) < MIN_MATCHES:
        return None
    t, m = best
    for tol in (3.0, 2.0, 2.0):
        t = _fit(xy[m[0]], rxy[m[1]])
        m = inliers(t, tol)
        if len(m[0]) < MIN_MATCHES:
            return None
    if abs(abs(t[0]) - 1) > 0.02:
        return None
    return t, m


def warp(plane: np.ndarray, t) -> np.ndarray:
    """Resample a plane onto the reference grid; NaN where the frame has no data."""
    from scipy.ndimage import affine_transform

    inv_a, inv_b = 1 / t[0], -t[1] / t[0]           # reference → frame
    c, s = inv_a.real, inv_a.imag                   # x = c·X − s·Y + bx ; y = s·X + c·Y + by
    return affine_transform(plane, [[c, s], [-s, c]], offset=[inv_b.imag, inv_b.real],
                            order=1, mode='constant', cval=np.nan, output=np.float32)


# ── The stack ─────────────────────────────────────────────────────────────────

class Stack:
    """Running mean and variance per pixel, with outlier rejection (satellites, planes)."""

    def __init__(self):
        self.mean = self.m2 = self.count = self.stars = None
        self.meta = {'frames': 0, 'rejected': 0, 'integration_s': 0.0, 'unmatched': 0}

    @classmethod
    def load(cls, state_dir: Path) -> 'Stack':
        s = cls()
        path = state_dir / 'state.npz'
        if path.exists():
            with np.load(path) as z:
                s.mean, s.m2, s.count, s.stars = z['mean'], z['m2'], z['count'], z['stars']
                s.meta = json.loads(str(z['meta']))
        return s

    def store(self, state_dir: Path) -> None:
        if self.mean is None:
            return
        tmp = state_dir / 'state.tmp.npz'
        np.savez(tmp, mean=self.mean, m2=self.m2, count=self.count, stars=self.stars,
                 meta=np.array(json.dumps(self.meta)))
        os.replace(tmp, state_dir / 'state.npz')

    def _start(self, planes, kw, binning, stars, skies) -> None:
        self.mean = planes.copy()
        self.m2 = np.zeros_like(planes)
        self.count = np.ones(planes.shape[1:], dtype=np.uint16)
        self.stars = stars
        self.meta.update(frames=1, unmatched=0, binning=binning, skies=skies,
                         integration_s=float(kw.get('EXPTIME', 0) or 0),
                         header={k: v for k, v in kw.items() if isinstance(v, (int, float, str))})

    def add(self, path: str) -> None:
        """Add one frame, or raise Rejected."""
        planes, kw, binning = load_frame(path)
        stars = find_stars(planes.mean(axis=0))
        skies = [_sky(p) for p in planes]

        if self.mean is None:
            if len(stars) < MIN_REF_STARS:
                raise Rejected(f'only {len(stars)} stars, too few to start the stack')
            self._start(planes, kw, binning, stars, skies)
            return
        if planes.shape != self.mean.shape:
            raise Rejected('image size differs from the stack')

        found = match_stars(stars, self.stars)
        if found is None:
            self.meta['unmatched'] += 1
            # The first frame may be the bad one (trailed, wrong field): do not let it
            # turn away the whole night.
            if (self.meta['frames'] <= 2 and self.meta['unmatched'] >= RESTART_AFTER
                    and len(stars) >= MIN_REF_STARS):
                self.meta['rejected'] += self.meta['frames']
                self._start(planes, kw, binning, stars, skies)
                return
            raise Rejected('stars do not match the stack (clouds, trailing or another field)')
        self.meta['unmatched'] = 0
        t, (i, j) = found

        # Transparency: bring star brightness and sky level to those of the reference.
        ratio = float(np.median(stars[i, 2] / self.stars[j, 2]))
        if ratio < MIN_FLUX_RATIO:
            raise Rejected(f'stars at {ratio * 100:.0f}% of their brightness (clouds)')
        gain = min(1 / ratio, 1 / MIN_FLUX_RATIO)

        ref_skies = self.meta['skies']
        aligned = np.empty_like(planes)
        for c, p in enumerate(planes):
            aligned[c] = (warp(p, t) - skies[c][0]) * gain + ref_skies[c][0]
        good = np.isfinite(aligned[0])
        if good.mean() < MIN_OVERLAP:
            raise Rejected(f'only {good.mean() * 100:.0f}% overlap with the stack')

        n = self.count
        if self.meta['frames'] >= 4:
            k = 4.0 + 8.0 / self.meta['frames']     # the variance is a rough guess at first
            for c in range(len(aligned)):
                level, sigma = ref_skies[c][0], max(ref_skies[c][1], skies[c][1] * gain)
                above = np.maximum(self.mean[c] - level, 0)
                # Expected spread: measured, but never under sky noise, plus shot noise and
                # seeing changes on stars, so that star cores are not clipped away.
                var = sigma ** 2 * (1 + above / max(level, sigma)) + (0.15 * above) ** 2
                var = np.maximum(var, self.m2[c] / np.maximum(n - 1, 1))
                good &= (aligned[c] - self.mean[c]) ** 2 <= k * k * var

        n += good
        for c in range(len(aligned)):
            d = np.where(good, aligned[c] - self.mean[c], 0)
            self.mean[c] += d / n
            self.m2[c] += d * np.where(good, aligned[c] - self.mean[c], 0)
        self.meta['frames'] += 1
        self.meta['integration_s'] += float(kw.get('EXPTIME', 0) or 0)


# ── Output ────────────────────────────────────────────────────────────────────

def render(stack: Stack):
    """Auto-stretched 8-bit picture: neutral sky, one midtones curve for all channels."""
    from PIL import Image

    planes = stack.mean
    step = int(np.ceil(max(planes.shape[1:]) / PREVIEW_MAX_PX))
    if step > 1:
        h, w = planes.shape[1] // step, planes.shape[2] // step
        planes = planes[:, :h * step, :w * step].reshape(len(planes), h, step, w, step).mean(axis=(2, 4))
    kw = stack.meta.get('header', {})
    wb = (float(kw.get('WB_RED', 1.5)), 1.0, float(kw.get('WB_BLUE', 1.3))) if len(planes) == 3 else (1.0,)
    flat = np.stack([(p - np.median(p)) * g for p, g in zip(planes, wb)])
    lum = flat.mean(axis=0)
    _, sigma = _sky(lum)
    black, white = -2.8 * sigma, max(float(np.percentile(lum, 99.9)), 10 * sigma)
    x = np.clip((flat - black) / (white - black), 0, 1)
    sky, target = -black / (white - black), 0.18
    # Midtones transfer function, with the balance that puts the sky at `target`.
    m = sky * (target - 1) / (2 * target * sky - target - sky)
    x = (m - 1) * x / ((2 * m - 1) * x - m)
    out = (np.clip(x, 0, 1) * 255).astype(np.uint8)
    return Image.fromarray(np.moveaxis(out, 0, 2) if len(out) == 3 else out[0])


def _save_jpeg(img, path: Path) -> None:
    tmp = path.with_name(path.name + '.tmp')
    img.save(str(tmp), 'JPEG', quality=88)
    os.replace(tmp, path)


def write_fits(stack: Stack, path: Path) -> None:
    """32-bit float FITS: the mean in ADU above the pedestal, 1 or 3 planes."""
    planes, meta = stack.mean, stack.meta
    kw, binning = meta.get('header', {}), meta.get('binning', 1)
    colour = len(planes) == 3
    cards = [('SIMPLE', True, 'file conforms to FITS standard'), ('BITPIX', -32, '32-bit float'),
             ('NAXIS', 3 if colour else 2, ''), ('NAXIS1', planes.shape[2], ''), ('NAXIS2', planes.shape[1], '')]
    if colour:
        cards.append(('NAXIS3', 3, 'R, G, B'))
    cards += [('PROGRAM', 'AstroPI', 'Live stack'),
              ('STACKCNT', int(meta['frames']), 'Frames in the stack'),
              ('LIVETIME', float(meta['integration_s']), '[s] Total exposure')]
    for key in ('OBJECT', 'EXPTIME', 'ISOSPEED', 'GAIN', 'OFFSET', 'INSTRUME', 'FOCAL', 'FOCALLEN', 'RA', 'DEC',
                'OBJCTRA', 'OBJCTDEC', 'WB_RED', 'WB_BLUE'):
        if key in kw:
            cards.append((key, kw[key], ''))
    for key in ('XPIXSZ', 'YPIXSZ'):
        if key in kw:
            cards.append((key, float(kw[key]) * binning, '[um] Pixel size, binning included'))
    for key in ('XBINNING', 'YBINNING'):
        cards.append((key, int(float(kw.get(key, 1) or 1)) * binning, 'Binning'))
    header = ''.join(raw_tools._format_fits_card(*c) for c in cards) + 'END'.ljust(80)
    header = header.ljust(-(-len(header) // 2880) * 2880).encode('ascii', 'replace')

    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + '.tmp')
    with open(tmp, 'wb') as f:
        f.write(header)
        data = planes.astype('>f4').tobytes()
        f.write(data + b'\0' * (-len(data) % 2880))
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def cmd_add(state_dir: Path, frames: list) -> dict:
    state_dir.mkdir(parents=True, exist_ok=True)
    stack = Stack.load(state_dir)
    before = stack.meta['frames']
    last_rejection = None
    for frame in frames:
        try:
            stack.add(frame)
        except Exception as e:  # noqa: BLE001 — one bad file must not end the stack
            stack.meta['rejected'] += 1
            why = str(e) if isinstance(e, Rejected) else f'{type(e).__name__}: {e}'
            last_rejection = why
            print(f'[live_stack] rejected {frame}: {why}', file=sys.stderr)
    # Before the first good frame there is no state to keep the count in: report it anyway.
    if stack.mean is not None:
        stack.store(state_dir)
        if stack.meta['frames'] != before or not (state_dir / 'preview.jpg').exists():
            _save_jpeg(render(stack), state_dir / 'preview.jpg')
    m = stack.meta
    return {'frames': m['frames'], 'integration_s': m['integration_s'], 'rejected': m['rejected'],
            'started': stack.mean is not None, 'last_rejection': last_rejection}


def cmd_save(state_dir: Path, output: Path) -> dict:
    stack = Stack.load(state_dir)
    if stack.mean is None:
        raise SystemExit('nothing stacked yet')
    write_fits(stack, output)
    # The gallery shows this one instead of a linear stretch.
    _save_jpeg(render(stack), raw_tools._preview_jpeg_path(str(output)))
    return {'path': str(output), 'frames': stack.meta['frames']}


if __name__ == '__main__':
    if len(sys.argv) >= 4 and sys.argv[1] == 'add':
        result = cmd_add(Path(sys.argv[2]), sys.argv[3:])
    elif len(sys.argv) == 4 and sys.argv[1] == 'save':
        result = cmd_save(Path(sys.argv[2]), Path(sys.argv[3]))
    else:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    print(json.dumps(result))
