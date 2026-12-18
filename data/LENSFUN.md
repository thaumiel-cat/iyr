# Lens database

`lensfun.tsv` is derived from the [lensfun](https://github.com/lensfun/lensfun)
lens database (`data/db`, commit `f6becae1fff2016dd4efeaef9373b4d43b995a4c`),
© the lensfun contributors, licensed under
[Creative Commons Attribution-ShareAlike 3.0](https://creativecommons.org/licenses/by-sa/3.0/).

Changes: only the distortion, TCA and vignetting calibrations of rectilinear
lenses (vignetting at the longest subject distance only) and the crop factors
of cameras were kept, and the XML was converted to tab-separated text
by `tools/lensfun_tsv.py`. This derived table is shared under the same
CC BY-SA 3.0 license. No lensfun library code is included in iyr.

To update it:

```bash
git clone --depth 1 https://github.com/lensfun/lensfun.git /tmp/lensfun
python3 -I tools/lensfun_tsv.py /tmp/lensfun/data/db > data/lensfun.tsv
```

## Format

Lines starting with `#` are comments. Fields are tab-separated.

- `C  maker  model  english-model  crop-factor`: a camera.
- `L  maker  model  mounts  crop-factor  aspect-ratio  distortion  tca  vignetting`:
  a lens. Each of the last three is `;`-separated and may be empty.
  - `distortion`: `focal=terms`, where `terms` is one of `p:a,b,c` (ptlens),
    `3:k1` (poly3) or `5:k1,k2` (poly5).
  - `tca`: `focal=vr,vb,cr,cb,br,bb`, lensfun's poly3 TCA model (a linear
    model is stored as `kr,kb,0,0,0,0`): red is found at
    `r·(vr + cr·r + br·r²)` relative to green, blue likewise.
  - `vignetting`: `focal@aperture=k1,k2,k3`, lensfun's pa model: brightness
    falls to `1 + k1·r² + k2·r⁴ + k3·r⁶`.

  Distortion and TCA use lensfun's (Hugin) convention, `r = 1` at half the
  short side of a sensor with the lens's crop factor and aspect ratio;
  vignetting uses `r = 1` at the corner of that sensor.
