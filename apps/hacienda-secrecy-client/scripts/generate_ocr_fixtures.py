#!/usr/bin/env python3
"""Generate the synthetic OCR corpus used by the Secrecy Client OCR tests.

The corpus is committed under `src-tauri/tests/fixtures/` so the native macOS
and Windows CI runners can OCR it offline with the Tesseract language packs the
bundle ships, without needing a Python imaging dependency at test time.

Regenerate only when a fixture must change:

    python3 apps/hacienda-secrecy-client/scripts/generate_ocr_fixtures.py

Requirements: Python 3 with Pillow (`python3 -m pip install pillow`) and a bold
TrueType font (DejaVu Sans Bold or Liberation Sans Bold).

Every fixture holds synthetic text only. No client document, path, or
identifier is used, and the app never reads these files at runtime.
"""

from __future__ import annotations

import hashlib
import io
import sys
from pathlib import Path

try:
    from PIL import Image, ImageDraw, ImageFont
except ImportError as error:  # pragma: no cover - maintainer tooling
    raise SystemExit(
        "Pillow is required to regenerate the OCR fixtures: "
        "python3 -m pip install pillow"
    ) from error

FIXTURE_DIR = Path(__file__).resolve().parents[1] / "src-tauri" / "tests" / "fixtures"

FONT_CANDIDATES = (
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/Library/Fonts/Arial Bold.ttf",
    "C:/Windows/Fonts/arialbd.ttf",
)

FONT_SIZE = 96
PADDING = 48

# A PDF page is measured in points and a page rendered at 150 dpi keeps one
# source pixel per rendered pixel with this ratio.
POINTS_PER_PIXEL = 72.0 / 150.0

# French and English sentences, each on one line, large enough for a reliable
# read at the resolution the PDF pages are rendered at.
FRENCH_TEXT = "Facture de location générale"
ENGLISH_TEXT = "Invoice summary"

# A native text layer long enough to clear the per-page quality gate, so the
# page is read from its own text instead of being sent to OCR.
NATIVE_TEXT = (
    "Hacienda native page keeps a readable text layer with enough meaningful "
    "words for the extraction quality gate on this synthetic document."
)


def load_font() -> ImageFont.FreeTypeFont:
    for candidate in FONT_CANDIDATES:
        if Path(candidate).is_file():
            return ImageFont.truetype(candidate, FONT_SIZE)
    raise SystemExit(
        "No bold TrueType font found. Install DejaVu Sans Bold or Liberation "
        f"Sans Bold, or add its path to FONT_CANDIDATES. Tried: {FONT_CANDIDATES}"
    )


def render_text_image(text: str, font: ImageFont.FreeTypeFont) -> Image.Image:
    """Render one line of black text on white, like a scanned page."""
    left, top, right, bottom = font.getbbox(text)
    width = right - left + 2 * PADDING
    height = bottom - top + 2 * PADDING
    image = Image.new("RGB", (width, height), "white")
    draw = ImageDraw.Draw(image)
    draw.text((PADDING - left, PADDING - top), text, font=font, fill="black")
    return image


def image_jpeg_bytes(image: Image.Image) -> bytes:
    """Encode the page image as a JPEG for the PDF image XObject."""
    buffer = io.BytesIO()
    image.convert("RGB").save(
        buffer, format="JPEG", quality=95, subsampling=0, optimize=True
    )
    return buffer.getvalue()


def escape_pdf_literal(text: str) -> bytes:
    encoded = text.encode("ascii")
    for character, replacement in ((b"\\", b"\\\\"), (b"(", b"\\("), (b")", b"\\)")):
        encoded = encoded.replace(character, replacement)
    return encoded


class PdfBuilder:
    """A minimal PDF writer: enough for one image page and one text page."""

    def __init__(self) -> None:
        self.objects: dict[int, bytes] = {}
        self.next_id = 1

    def reserve(self) -> int:
        object_id = self.next_id
        self.next_id += 1
        return object_id

    def add(self, object_id: int, body: bytes) -> int:
        self.objects[object_id] = body
        return object_id

    def add_stream(self, dictionary: str, data: bytes) -> int:
        object_id = self.reserve()
        header = f"<< {dictionary} /Length {len(data)} >>\nstream\n".encode("ascii")
        self.objects[object_id] = header + data + b"\nendstream"
        return object_id

    def build(self, pages_id: int, catalog_id: int) -> bytes:
        out = bytearray(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")
        offsets: dict[int, int] = {}
        for object_id in sorted(self.objects):
            offsets[object_id] = len(out)
            out += f"{object_id} 0 obj\n".encode("ascii")
            out += self.objects[object_id]
            out += b"\nendobj\n"
        xref_offset = len(out)
        size = max(self.objects) + 1
        out += f"xref\n0 {size}\n".encode("ascii")
        out += b"0000000000 65535 f\r\n"
        for object_id in range(1, size):
            # The xref entry is exactly 20 bytes; CR LF is one of the two
            # end-of-line markers the format allows, and it keeps the table
            # free of trailing spaces.
            out += f"{offsets[object_id]:010d} 00000 n\r\n".encode("ascii")
        out += (
            f"trailer\n<< /Size {size} /Root {catalog_id} 0 R >>\n"
            f"startxref\n{xref_offset}\n%%EOF\n"
        ).encode("ascii")
        return bytes(out)


def image_page(
    builder: PdfBuilder,
    pages_id: int,
    image: Image.Image,
    jpeg: bytes,
) -> int:
    """A page whose only content is a full-page image: a scanned document."""
    width, height = image.size
    # One image pixel is 72/150 pt, so a page rendered at 150 dpi keeps the
    # source resolution: the OCR input is the image itself, not a resample.
    page_width = round(width * POINTS_PER_PIXEL)
    page_height = round(height * POINTS_PER_PIXEL)
    image_id = builder.reserve()
    builder.add(
        image_id,
        (
            f"<< /Type /XObject /Subtype /Image /Width {width} /Height {height} "
            "/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode "
            f"/Length {len(jpeg)} >>\nstream\n"
        ).encode("ascii")
        + jpeg
        + b"\nendstream",
    )
    content = (
        f"q {page_width} 0 0 {page_height} 0 0 cm /Im0 Do Q\n"
    ).encode("ascii")
    content_id = builder.add_stream("", content)
    page_id = builder.reserve()
    builder.add(
        page_id,
        (
            f"<< /Type /Page /Parent {pages_id} 0 R "
            f"/MediaBox [0 0 {page_width} {page_height}] "
            f"/Resources << /XObject << /Im0 {image_id} 0 R >> >> "
            f"/Contents {content_id} 0 R >>"
        ).encode("ascii"),
    )
    return page_id


def native_text_page(builder: PdfBuilder, pages_id: int, text: str) -> int:
    """A page with its own text layer: no OCR is needed to read it."""
    font_id = builder.reserve()
    builder.add(
        font_id,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica "
        b"/Encoding /WinAnsiEncoding >>",
    )
    content = b"BT /F1 14 Tf 40 720 Td (" + escape_pdf_literal(text) + b") Tj ET\n"
    content_id = builder.add_stream("", content)
    page_id = builder.reserve()
    builder.add(
        page_id,
        (
            f"<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 612 792] "
            f"/Resources << /Font << /F1 {font_id} 0 R >> >> "
            f"/Contents {content_id} 0 R >>"
        ).encode("ascii"),
    )
    return page_id


def png_bytes(image: Image.Image) -> bytes:
    buffer = io.BytesIO()
    image.save(buffer, format="PNG", optimize=True)
    return buffer.getvalue()


def write(path: Path, payload: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(payload)
    digest = hashlib.sha256(payload).hexdigest()
    print(f"{path.name}: {len(payload)} bytes, sha256 {digest}")


def main() -> int:
    font = load_font()
    french = render_text_image(FRENCH_TEXT, font)
    english = render_text_image(ENGLISH_TEXT, font)

    write(FIXTURE_DIR / "ocr-fra.png", png_bytes(french))
    write(FIXTURE_DIR / "ocr-eng.png", png_bytes(english))

    scanned = PdfBuilder()
    scanned_pages_id = scanned.reserve()
    scanned_page_id = image_page(scanned, scanned_pages_id, french, image_jpeg_bytes(french))
    scanned.objects[scanned_pages_id] = (
        f"<< /Type /Pages /Kids [{scanned_page_id} 0 R] /Count 1 >>".encode("ascii")
    )
    scanned_catalog_id = scanned.reserve()
    scanned.objects[scanned_catalog_id] = (
        f"<< /Type /Catalog /Pages {scanned_pages_id} 0 R >>".encode("ascii")
    )
    write(FIXTURE_DIR / "ocr-scanned.pdf", scanned.build(scanned_pages_id, scanned_catalog_id))

    native = PdfBuilder()
    native_pages_id = native.reserve()
    native_page_id = native_text_page(native, native_pages_id, NATIVE_TEXT)
    native.objects[native_pages_id] = (
        f"<< /Type /Pages /Kids [{native_page_id} 0 R] /Count 1 >>".encode("ascii")
    )
    native_catalog_id = native.reserve()
    native.objects[native_catalog_id] = (
        f"<< /Type /Catalog /Pages {native_pages_id} 0 R >>".encode("ascii")
    )
    write(FIXTURE_DIR / "ocr-native.pdf", native.build(native_pages_id, native_catalog_id))

    mixed = PdfBuilder()
    mixed_pages_id = mixed.reserve()
    mixed_native_page_id = native_text_page(mixed, mixed_pages_id, NATIVE_TEXT)
    mixed_image_page_id = image_page(mixed, mixed_pages_id, english, image_jpeg_bytes(english))
    mixed.objects[mixed_pages_id] = (
        f"<< /Type /Pages /Kids [{mixed_native_page_id} 0 R {mixed_image_page_id} 0 R] "
        "/Count 2 >>"
    ).encode("ascii")
    mixed_catalog_id = mixed.reserve()
    mixed.objects[mixed_catalog_id] = (
        f"<< /Type /Catalog /Pages {mixed_pages_id} 0 R >>".encode("ascii")
    )
    write(FIXTURE_DIR / "ocr-mixed.pdf", mixed.build(mixed_pages_id, mixed_catalog_id))
    return 0


if __name__ == "__main__":
    sys.exit(main())
