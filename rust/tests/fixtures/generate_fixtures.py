"""Generates the binary fixtures used by the Rust test-suite.

Run with the project virtualenv from the repository root:

    .venv/bin/python rust/tests/fixtures/generate_fixtures.py

The fixtures double as the Phase 0 corpus for behaviour comparisons against the
Python implementation (design spec §4.2 / §6 Phase 0).
"""

from __future__ import annotations

import gzip
import struct
import tempfile
import zlib
from pathlib import Path

import piexif
import piexif.helper
from PIL import Image, ImageCms, PngImagePlugin

HERE = Path(__file__).resolve().parent


def chunk(kind: bytes, data: bytes) -> bytes:
    return (
        struct.pack(">I", len(data))
        + kind
        + data
        + struct.pack(">I", zlib.crc32(kind + data))
    )


def make_png(
    path: Path,
    depth: int,
    color: int,
    mode: str,
    payload: bytes,
    compression: str = "info",
    filter_type: int = 0,
    length: int | None = None,
    size: tuple[int, int] = (40, 30),
) -> None:
    """Creates a raw PNG with a Stealth PNG Info payload in the low bits."""
    channels = {2: 3, 4: 2, 6: 4}[color]
    width, height = size
    sample_bytes = depth // 8
    bpp = channels * sample_bytes
    rows = [bytearray([128] * (width * bpp)) for _ in range(height)]
    if compression == "gzip":
        data = gzip.compress(payload, mtime=0)
    elif compression == "zlib":
        data = zlib.compress(payload)
    else:
        data = payload
    signature = (b"stealth_png" if mode == "alpha" else b"stealth_rgb") + (
        b"info" if compression == "info" else b"comp"
    )
    encoded = signature + struct.pack(
        ">I", len(data) * 8 if length is None else length
    ) + data
    channel_list = [channels - 1] if mode == "alpha" else [0, 1, 2]
    for index in range(len(encoded) * 8):
        pixel, channel = divmod(index, len(channel_list))
        x, y = divmod(pixel, height)
        offset = x * bpp + channel_list[channel] * sample_bytes + sample_bytes - 1
        rows[y][offset] = (rows[y][offset] & 254) | (
            (encoded[index // 8] >> (7 - index % 8)) & 1
        )
    encoded_rows = bytearray()
    for y, row in enumerate(rows):
        encoded_rows.append(filter_type)
        for x, value in enumerate(row):
            left = row[x - bpp] if x >= bpp else 0
            above = rows[y - 1][x] if y else 0
            upper_left = rows[y - 1][x - bpp] if y and x >= bpp else 0
            if filter_type == 0:
                predictor = 0
            elif filter_type == 1:
                predictor = left
            elif filter_type == 2:
                predictor = above
            elif filter_type == 3:
                predictor = (left + above) // 2
            else:
                p = left + above - upper_left
                predictor = min((left, above, upper_left), key=lambda v: abs(p - v))
            encoded_rows.append((value - predictor) & 255)
    ihdr = struct.pack(">IIBBBBB", width, height, depth, color, 0, 0, 0)
    compressed = zlib.compress(bytes(encoded_rows))
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", compressed[:13])
        + chunk(b"IDAT", compressed[13:])
        + chunk(b"IEND", b"")
    )


def plain_png(path: Path, depth: int, color: int, size=(7, 5)) -> None:
    """Creates a 16-bit PNG without any stealth payload."""
    import random

    random.seed(depth + color)
    channels = {0: 1, 2: 3, 4: 2, 6: 4}[color]
    width, height = size
    rows = bytearray()
    for _ in range(height):
        rows.append(0)
        for _ in range(width * channels):
            rows.extend(struct.pack(">H", random.randrange(0, 65536)))
    ihdr = struct.pack(">IIBBBBB", width, height, depth, color, 0, 0, 0)
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(rows)))
        + chunk(b"IEND", b"")
    )


def write_text_png() -> None:
    info = PngImagePlugin.PngInfo()
    info.add_text("parameters", "a cat\nSteps: 20")
    info.add_text("Description", "NovelAI text")
    info.add_itxt("XML:com.adobe.xmp", '<x:xmpmeta xmlns:x="adobe:ns:meta/">m</x:xmpmeta>')
    exif = piexif.dump({"0th": {piexif.ImageIFD.Orientation: 1}})
    profile = ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes()
    Image.new("RGBA", (4, 3), (100, 30, 20, 0)).save(
        HERE / "text.png", pnginfo=info, exif=exif, icc_profile=profile
    )


def write_tail_text_png() -> None:
    """A PNG whose text chunks appear after IDAT."""
    base = HERE / "text.png"
    data = base.read_bytes()
    pos = 8
    out = bytearray(data[:8])
    idat_end = None
    while pos < len(data):
        length = struct.unpack(">I", data[pos : pos + 4])[0]
        kind = data[pos + 4 : pos + 8]
        total = 12 + length
        if kind == b"IDAT":
            idat_end = len(out) + total
        out.extend(data[pos : pos + total])
        pos += total
    # Insert a tEXt chunk after the last IDAT.
    extra = chunk(b"tEXt", b"TailKey\0tail value")
    assert idat_end is not None
    out = out[:idat_end] + extra + out[idat_end:]
    (HERE / "tail-text.png").write_bytes(bytes(out))


def write_gifs() -> None:
    first = Image.new("RGBA", (6, 6), "red")
    second = Image.new("RGBA", (6, 6), "blue")
    first.save(
        HERE / "anim.gif",
        save_all=True,
        append_images=[second],
        duration=[70, 130],
        loop=2,
        comment=b"gif prompt",
    )
    first.save(HERE / "once.gif", save_all=True, append_images=[second], duration=[70, 130])

    frames = []
    for colour, box in (
        ("red", (0, 0, 8, 8)),
        ("blue", (2, 2, 4, 4)),
        ("green", (0, 0, 8, 8)),
    ):
        image = Image.new("RGB", (8, 8), "white")
        image.paste(Image.new("RGB", (box[2], box[3]), colour), (box[0], box[1]))
        frames.append(image.convert("P"))
    frames[0].save(
        HERE / "optimized.gif",
        save_all=True,
        append_images=frames[1:],
        duration=[100, 200, 300],
        loop=0,
        disposal=[2, 3, 1],
        optimize=True,
    )

    # Background-colour disposal: the canvas keeps an opaque background colour
    # while a transparent frame is disposed to background (BUG-01 candidate).
    canvas = Image.new("P", (8, 8), 0)
    canvas.putpalette([255, 0, 0, 0, 0, 255, 0, 255, 0] + [0] * 759)
    frame_a = canvas.copy()
    for x in range(8):
        frame_a.putpixel((x, 0), 1)
    frame_b = Image.new("P", (8, 8), 0)
    frame_b.putpalette(canvas.getpalette())
    frame_b.paste(2, (3, 3, 6, 6))
    frame_a.save(
        HERE / "background-disposal.gif",
        save_all=True,
        append_images=[frame_b],
        duration=[100, 100],
        loop=0,
        disposal=[2, 1],
        transparency=0,
    )


def write_cmyk_icc_jpeg() -> None:
    """A CMYK JPEG with an embedded ICC profile.

    The checked-in fixture carries a large profile that Pillow cannot
    synthesize reproducibly (lcms2 stamps the creation time), so it is kept as
    a checked-in binary and only created when it is missing.
    """
    path = HERE / "cmyk-icc.jpg"
    if path.exists():
        return
    profile = ImageCms.createProfile("sRGB")
    icc = ImageCms.ImageCmsProfile(profile).tobytes()
    image = Image.new("CMYK", (8, 6))
    for y in range(6):
        for x in range(8):
            image.putpixel((x, y), ((x * 32) % 256, (y * 40) % 256, 64, 32))
    image.save(path, icc_profile=icc)


def write_jpegs() -> None:
    exif = piexif.dump({"0th": {piexif.ImageIFD.Orientation: 6}})
    Image.new("RGB", (2, 3), "green").save(HERE / "rotated.jpg", exif=exif)
    Image.new("CMYK", (4, 4), (0, 200, 0, 0)).save(HERE / "cmyk.jpg")
    write_cmyk_icc_jpeg()
    Image.new("RGB", (4, 4), "red").save(HERE / "plain.jpg")
    Image.new("L", (4, 4), 128).save(HERE / "gray.jpg")
    try:
        first = Image.new("RGB", (4, 4), "red")
        second = Image.new("RGB", (4, 4), "blue")
        first.save(
            HERE / "mpo.jpg",
            format="MPO",
            save_all=True,
            append_images=[second],
        )
    except Exception as exc:  # pragma: no cover - Pillow build dependent
        print(f"MPO fixture skipped: {exc}")

    # JPEG whose SOF precision is not 8: patch the SOS/SOF precision byte.
    data = bytearray((HERE / "plain.jpg").read_bytes())
    pos = 2
    while pos + 4 < len(data):
        if data[pos] != 0xFF:
            break
        marker = data[pos + 1]
        length = struct.unpack(">H", data[pos + 2 : pos + 4])[0]
        if marker in (0xC0, 0xC1, 0xC2):
            data[pos + 4] = 12
            break
        pos += 2 + length
    (HERE / "precision12.jpg").write_bytes(bytes(data))


def write_apng() -> None:
    frames = [Image.new("RGBA", (6, 6), c) for c in ("white", "red", "blue")]
    frames[0].save(
        HERE / "apng-standard.png",
        save_all=True,
        append_images=[frames[1], frames[2]],
        duration=[70, 130, 50],
        loop=2,
    )
    frames[0].save(
        HERE / "apng-separate.png",
        save_all=True,
        default_image=True,
        append_images=[frames[1], frames[2]],
        duration=[70, 130],
        loop=2,
    )
    # acTL declares an animation but no fcTL/fdAT chunks exist: the default
    # image is the only content, so the frame loop ends up empty.
    width = height = 6
    rows = bytearray()
    for _ in range(height):
        rows.append(0)
        for _ in range(width):
            rows.extend(b"\xff\xff\xff\xff")
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    (HERE / "apng-default-only.png").write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"acTL", struct.pack(">II", 1, 0))
        + chunk(b"IDAT", zlib.compress(bytes(rows)))
        + chunk(b"IEND", b"")
    )


def write_oriented_jpeg_with_comment() -> None:
    """Orientation plus an Exif comment: rotating the pixels must keep the
    comment and drop the orientation tag."""
    image = Image.new("RGB", (3, 2), "red")
    exif = piexif.dump(
        {
            "0th": {piexif.ImageIFD.Orientation: 6},
            "Exif": {
                piexif.ExifIFD.UserComment: piexif.helper.UserComment.dump(
                    "rotated comment", encoding="unicode"
                )
            },
        }
    )
    image.save(HERE / "rotated-comment.jpg", exif=exif)


def write_16bit_apng() -> None:
    """A 16-bit APNG (unsupported by the Rust version by design)."""
    width = height = 4
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rows.extend(struct.pack(">HHHH", x * 4000, y * 4000, 0x8000, 0xFFFF))
    ihdr = struct.pack(">IIBBBBB", width, height, 16, 6, 0, 0, 0)
    actl = struct.pack(">II", 1, 0)
    fctl = struct.pack(">IIIIIHHBB", 0, width, height, 0, 0, 1, 10, 0, 0)
    data = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"acTL", actl)
        + chunk(b"fcTL", fctl)
        + chunk(b"IDAT", zlib.compress(bytes(rows)))
        + chunk(b"IEND", b"")
    )
    (HERE / "apng-16bit.png").write_bytes(data)


def write_stealth() -> None:
    for depth, color, mode in (
        (8, 2, "rgb"),
        (8, 6, "rgb"),
        (8, 6, "alpha"),
        (8, 4, "alpha"),
        (16, 2, "rgb"),
        (16, 6, "rgb"),
        (16, 6, "alpha"),
        (16, 4, "alpha"),
    ):
        for compression in ("info", "gzip", "zlib"):
            for filter_type in range(5):
                name = f"stealth-{depth}-{color}-{mode}-{compression}-{filter_type}.png"
                text = f"生成情報 {depth}-{color}-{mode}-{compression}-{filter_type}"
                make_png(
                    HERE / name,
                    depth,
                    color,
                    mode,
                    text.encode(),
                    compression,
                    filter_type,
                )
    make_png(HERE / "stealth-bad-length.png", 16, 6, "alpha", b"abc", length=7)
    make_png(HERE / "stealth-bad-utf8.png", 8, 6, "alpha", b"\xff")
    for depth, color in ((16, 0), (16, 2), (16, 4), (16, 6)):
        plain_png(HERE / f"plain16-gray{color}.png", depth, color)


def _idat_stream(path: Path) -> bytes:
    """Concatenates the IDAT payloads of a PNG file (the zlib stream)."""
    data = path.read_bytes()
    position = 8
    stream = bytearray()
    while position + 8 <= len(data):
        length = struct.unpack(">I", data[position : position + 4])[0]
        kind = data[position + 4 : position + 8]
        if kind == b"IDAT":
            stream.extend(data[position + 8 : position + 8 + length])
        position += 12 + length
    return bytes(stream)


def _frame_stream(color: str, size: tuple[int, int]) -> bytes:
    """zlib stream of one filter-0 RGBA frame."""
    width, height = size
    pixel = Image.new("RGBA", size, color).tobytes()
    stride = width * 4
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        rows.extend(pixel[y * stride : (y + 1) * stride])
    return zlib.compress(bytes(rows))


def _apng(path: Path, default_stream: bytes, size: tuple[int, int], frames) -> None:
    """APNG with a separate default image (IDAT) and `frames` animation frames.

    `frames` is a list of `(colour, delay_num, delay_den)`; the timings are the
    same shape Pillow writes.
    """
    width, height = size
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    data = bytearray(b"\x89PNG\r\n\x1a\n")
    data += chunk(b"IHDR", ihdr)
    data += chunk(b"acTL", struct.pack(">II", len(frames), 0))
    data += chunk(b"IDAT", default_stream)
    sequence = 0
    for color, delay_num, delay_den in frames:
        fctl = struct.pack(
            ">IIIIIHHBB", sequence, width, height, 0, 0, delay_num, delay_den, 0, 0
        )
        data += chunk(b"fcTL", fctl)
        sequence += 1
        data += chunk(b"fdAT", struct.pack(">I", sequence) + _frame_stream(color, size))
        sequence += 1
    data += chunk(b"IEND", b"")
    path.write_bytes(bytes(data))


def write_apng_stealth() -> None:
    """APNGs whose default image carries a Stealth PNG Info payload.

    The Stealth text is read from the frame the image is opened with, which for
    a separate default image is the IDAT image and not an animation frame.
    `apng-default-stealth-single.png` leaves one animation frame (the still
    branch of the conversion) and `apng-default-stealth.png` two (the animation
    branch).
    """
    size = (40, 30)
    payload = "生成情報 default-image".encode()
    with tempfile.TemporaryDirectory() as temporary:
        still = Path(temporary) / "still.png"
        make_png(still, 8, 6, "alpha", payload, "info", 0, size=size)
        default_stream = _idat_stream(still)
    _apng(
        HERE / "apng-default-stealth-single.png",
        default_stream,
        size,
        [("red", 70, 1000)],
    )
    _apng(
        HERE / "apng-default-stealth.png",
        default_stream,
        size,
        [("red", 70, 1000), ("blue", 130, 1000)],
    )
    # Default image plus one animation frame: the conversion has to fall back to
    # a still image.
    _apng(
        HERE / "apng-default-single.png",
        _frame_stream("white", size),
        size,
        [("red", 70, 1000)],
    )


def write_expected_reference() -> None:
    """Writes Pillow's own decode/read results as the expected values.

    The pixel and metadata checks compare against these files instead of the
    Rust decoders, so a systematic error in the Rust side cannot make both
    sides of a comparison wrong in the same way.
    """
    for name in ("plain.jpg", "sample.png"):
        with Image.open(HERE / name) as image:
            (HERE / f"{name}.rgb").write_bytes(image.convert("RGB").tobytes())
    with Image.open(HERE / "text.png") as image:
        (HERE / "text.png.icc").write_bytes(image.info.get("icc_profile") or b"")
        (HERE / "text.png.xmp").write_bytes(image.info.get("xmp") or b"")


def write_misc() -> None:
    (HERE / "broken.png").write_bytes(b"not a PNG at all")
    Image.new("RGB", (2, 2), "red").save(HERE / "sample.png")
    Image.new("RGB", (3, 3), "blue").save(HERE / "sample.jpg")
    (HERE / "sample.webp").write_bytes(b"copied webp")
    (HERE / "sample.png.webp").write_bytes(b"copied name collision")
    info = PngImagePlugin.PngInfo()
    info.add_text("parameters", "prompt only")
    Image.new("RGB", (3, 3)).save(HERE / "plain-parameters.png", pnginfo=info)
    conflict = piexif.helper.UserComment.dump("original comment", encoding="unicode")
    exif = piexif.dump({"Exif": {piexif.ExifIFD.UserComment: conflict}})
    info = PngImagePlugin.PngInfo()
    info.add_text("parameters", "new prompt")
    Image.new("RGB", (3, 3), "blue").save(
        HERE / "conflict.png", pnginfo=info, exif=exif
    )
    write_crc_mismatch()


def write_crc_mismatch() -> None:
    """A PNG whose IDAT CRC is wrong (design spec §3.4: PNG の CRC 不一致).

    The pixel data itself is valid. Pillow's reader does not verify chunk CRCs
    and converts the file; the Rust side recomputes the CRC, converts it and
    reports a warning, so the two implementations agree.
    """
    width, height = 2, 2
    rows = b"".join(b"\x00" + b"\xff\x00\x00" * width for _ in range(height))
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    data = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )
    # Flip the last byte of the IDAT CRC (the 4 bytes before IEND's length).
    crc_offset = data.rindex(b"IEND") - 4 - 1
    damaged = bytearray(data)
    damaged[crc_offset] ^= 0xff
    (HERE / "crc-mismatch.png").write_bytes(bytes(damaged))


def main() -> None:
    HERE.mkdir(parents=True, exist_ok=True)
    write_text_png()
    write_tail_text_png()
    write_gifs()
    write_jpegs()
    write_apng()
    write_oriented_jpeg_with_comment()
    write_16bit_apng()
    write_stealth()
    write_apng_stealth()
    write_expected_reference()
    write_misc()
    print(f"fixtures written to {HERE}")


if __name__ == "__main__":
    main()
