# Regenerates the JPEG 2000 fixtures in this directory.
#
#   uv run --with Pillow gen_jpx_fixtures.py
#
# Pillow's bundled OpenJPEG is used only at fixture-generation time; the
# decoder under test (hayro-jpeg2000) is pure Rust. Lossless (reversible 5/3)
# fixtures come with byte-exact .raw references; the lossy (irreversible 9/7)
# fixture is checked with a tolerance.
import io
import pathlib

from PIL import Image

OUT = pathlib.Path(__file__).parent
W, H = 32, 24


def rgb_pattern():
    img = Image.new("RGB", (W, H))
    px = img.load()
    for y in range(H):
        for x in range(W):
            # Smooth gradients plus hard quadrant edges.
            r = (x * 255) // (W - 1)
            g = (y * 255) // (H - 1)
            b = 255 if (x >= W // 2) != (y >= H // 2) else 0
            px[x, y] = (r, g, b)
    return img


def gray_pattern():
    img = Image.new("L", (W, H))
    px = img.load()
    for y in range(H):
        for x in range(W):
            px[x, y] = (x * 8 + y * 3) % 256
    return img


def rgba_pattern():
    img = rgb_pattern().convert("RGBA")
    px = img.load()
    for y in range(H):
        for x in range(W):
            r, g, b, _ = px[x, y]
            px[x, y] = (r, g, b, (x * 255) // (W - 1))
    return img


rgb = rgb_pattern()
rgb.save(OUT / "rgb.jp2", irreversible=False)
(OUT / "rgb_ref.raw").write_bytes(rgb.tobytes())

gray = gray_pattern()
gray.save(OUT / "gray.j2k", irreversible=False)
(OUT / "gray_ref.raw").write_bytes(gray.tobytes())

rgba = rgba_pattern()
rgba.save(OUT / "rgba.jp2", irreversible=False)
(OUT / "rgba_ref.raw").write_bytes(rgba.tobytes())

# Keep the lossy rate mild (2:1): heavily truncated codestreams leave the
# reconstruction of missing coefficient bits decoder-defined, which makes
# codec-to-codec comparisons meaningless at aggressive rates.
rgb.save(OUT / "rgb_lossy.jp2", irreversible=True, quality_mode="rates", quality_layers=[2])
# The lossy reference is OpenJPEG's own decode of the lossy file (the 9/7
# wavelet is not exactly invertible), so the Rust decoder is compared
# codec-to-codec with a small tolerance.
lossy_ref = Image.open(OUT / "rgb_lossy.jp2").convert("RGB")
(OUT / "rgb_lossy_ref.raw").write_bytes(lossy_ref.tobytes())

# Two colour channels in a raw codestream (no JP2 boxes): what a 2-colorant
# DeviceN image carries. Pillow's "LA" mode is just two 8-bit components here.
def two_channel_pattern():
    img = Image.new("LA", (W, H))
    px = img.load()
    for y in range(H):
        for x in range(W):
            px[x, y] = ((x * 255) // (W - 1), (y * 255) // (H - 1))
    return img


two = two_channel_pattern()
two.save(OUT / "two_channel.j2k", irreversible=False)
(OUT / "two_channel_ref.raw").write_bytes(two.tobytes())

# Black and white columns with one decomposition in the tile and four in
# the main header. Reuse the same 8-bit gray geometry, moving the encoder's
# COD and QCD into the tile header so they override the main defaults.
stripes = Image.frombytes("L", (W, H), bytes([0, 255]) * (W * H // 2))
encoded = io.BytesIO()
stripes.save(encoded, "JPEG2000", no_jp2=True, num_resolutions=2, irreversible=False)
stream = encoded.getvalue()
main = (OUT / "gray.j2k").read_bytes().split(b"\xff\x90", 1)[0]
tile = stream[stream.index(b"\xff\x90"):]
override = stream[stream.index(b"\xff\x52"):stream.index(b"\xff\x90")]
# Psot (bytes 6..10) covers the 12-byte SOT marker segment and all tile data.
length = int.from_bytes(tile[6:10], "big") + len(override)
tile = tile[:6] + length.to_bytes(4, "big") + tile[10:12] + override + tile[12:]
striped_path = OUT / "tile_override.j2k"
striped_path.write_bytes(main + tile)
assert Image.open(striped_path).tobytes() == stripes.tobytes()

# Negative 5/3 filter weights can drive alpha below red on the third column.
row = bytes([0, 0, 0, 255, 0, 0, 0, 0, 64, 0, 0, 64, 0, 0, 0, 0])
associated = Image.frombytes("RGBA", (W, H), row * (W * H // 4))
associated.save(OUT / "premultiplied.jp2", irreversible=False, mct=0)
assert Image.open(OUT / "premultiplied.jp2").tobytes() == associated.tobytes()

for name in ("rgb.jp2", "gray.j2k", "rgba.jp2", "rgb_lossy.jp2", "two_channel.j2k"):
    data = (OUT / name).read_bytes()
    print(f"{name}: {len(data)} bytes, magic {data[:12].hex()}")
