"""testkit.control_client's pictures: a snapshot's PNG decoded, compared, counted and written back."""
import io

import png

from testkit.control_client import Image, snapshot


def _png(rows_of_pixels) -> bytes:
    out = io.BytesIO()
    png.Writer(width=len(rows_of_pixels[0]), height=len(rows_of_pixels), greyscale=False).write(
        out, [[v for px in r for v in px] for r in rows_of_pixels])
    return out.getvalue()


class FakeClient:
    def __init__(self, data, size=None): self.data, self.size = data, size

    def snapshot(self, timeout=None):
        img = Image.from_png(self.data)
        w, h = self.size or (img.width, img.height)
        return w, h, self.data


def test_snapshot_decodes(tmp_path):
    data = _png([[(0, 0, 0)] * 4, [(1, 2, 3)] * 4])
    img = snapshot(FakeClient(data), tmp_path / 's.png')
    assert (img.width, img.height, img.colours()) == (4, 2, 2) and img.pixel(3, 1) == (1, 2, 3)
    assert (tmp_path / 's.png').read_bytes() == data                   # natemu's PNG, as sent
    try: snapshot(FakeClient(data, (5, 2))); raise AssertionError('a size not the answer\'s must fail')
    except RuntimeError as e: assert '4 x 2' in str(e)


def test_count_on_a_fixture_png(tmp_path):
    img = Image.from_png(_png([[(0, 0, 0), (10, 10, 10), (12, 9, 10), (255, 255, 255)]]))
    assert img.count((10, 10, 10)) == 1 and img.count((10, 10, 10), tolerance=2) == 2 and img.count((1, 2, 3)) == 0
    again = Image.from_png(Image(img.width, img.height, img.rgb).save_png(tmp_path / 'e.png').read_bytes())
    assert again.rgb == img.rgb                                         # encoded here when no PNG came with it


def test_pictures_compare():
    a = Image.from_png(_png([[(0, 0, 0)] * 4, [(1, 2, 3)] * 4]))
    b = Image.from_png(_png([[(0, 0, 0)] * 4, [(1, 2, 3)] * 3 + [(9, 9, 9)]]))
    assert a.diff(a) == 0 and a.diff(b) == 1 / 8 and a.digest != b.digest
    assert a.diff(Image.from_png(_png([[(0, 0, 0)] * 5, [(1, 2, 3)] * 5]))) == 1.0      # another size
