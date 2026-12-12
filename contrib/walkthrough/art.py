"""Drawing primitives and motion graphics for a 1920 × 1080 frame."""
from functools import lru_cache
from math import cos, pi, sin, tau

import cairo

W, H = 1920, 1080
INK, PANEL, EDGE = '071517', '11292C', '3A555A'
WHITE, MUTED = 'F5FAF6', 'BDD2D2'
LIME, AQUA, IRIS, PEACH = 'C6F482', '6BEAD8', 'C6B5FF', 'FFAB88'


def ease(t, start=0, duration=0.7):
    u = min(1, max(0, (t - start) / duration))
    return u * u * (3 - 2 * u)


@lru_cache(None)
def rgb(color):
    return tuple(v / 255 for v in bytes.fromhex(color))


def gradient(start, end, *colors):
    g = cairo.LinearGradient(*start, *end)
    for i, color in enumerate(colors):
        g.add_color_stop_rgb(i / (len(colors) - 1), *rgb(color))
    return g


class Canvas(cairo.Context):
    def ink(self, color, alpha=1):
        if isinstance(color, str):
            self.set_source_rgba(*rgb(color), alpha)
        else:
            self.set_source(color)

    def rounded(self, x, y, w, h, r):
        self.new_sub_path()
        for i, (a, b) in enumerate([(x + w - r, y + r), (x + w - r, y + h - r),
                                    (x + r, y + h - r), (x + r, y + r)]):
            self.arc(a, b, r, (i - 1) * pi / 2, i * pi / 2)
        self.close_path()

    def rect(self, x, y, w, h, color, r=22, border=None, alpha=1):
        self.rounded(x, y, w, h, min(r, w / 2, h / 2))
        self.ink(color, alpha)
        self.fill_preserve()
        if border:
            self.ink(border)
            self.set_line_width(2)
            self.stroke()
        self.new_path()

    def panel(self, x, y, w, h, color=PANEL):
        for i in range(1, 12, 2):
            self.rect(x - i, y + i, w + i * 2, h + i, '00080C', 32 + i, alpha=.055)
        self.rect(x, y, w, h, color, 32, EDGE)

    def dot(self, x, y, r, color, alpha=1):
        self.arc(x, y, r, 0, tau)
        self.ink(color, alpha)
        self.fill()

    def glow(self, x, y, r, color, opacity):
        g = cairo.RadialGradient(x, y, 0, x, y, r)
        for at, strength in [(0, 1), (.26, .69), (.65, .16), (1, 0)]:
            g.add_color_stop_rgba(at, *rgb(color), opacity * strength)
        self.dot(x, y, r, g)

    def line(self, points, color, width=2, alpha=1):
        self.set_line_cap(cairo.LINE_CAP_ROUND)
        self.set_line_join(cairo.LINE_JOIN_ROUND)
        self.move_to(*points[0])
        for point in points[1:]:
            self.line_to(*point)
        self.ink(color, alpha)
        self.set_line_width(width)
        self.stroke()

    def check(self, x, y, color=LIME):
        self.line([(x - 13, y), (x - 3, y + 10), (x + 15, y - 11)], color, 6)

    def text(self, x, y, s, size=42, color=WHITE, bold=False, mono=False, align='left'):
        self.select_font_face('JetBrains Mono' if mono else 'Fira Sans',
                              cairo.FONT_SLANT_NORMAL, int(bold))
        self.set_font_size(size)
        width = self.text_extents(s).x_advance
        x -= width * {'left': 0, 'center': .5, 'right': 1}[align]
        self.move_to(x, y + size * .34)
        self.ink(color)
        self.show_text(s)
        return x + width

    def type(self, x, y, s, t, duration=1.6, size=40, color=AQUA):
        part = s[:round(len(s) * min(1, max(0, t / duration)))]
        end = self.text(x, y, part, size, color, mono=True)
        if 0 <= t < duration + .45:
            self.rect(end + 5, y - size * .5, 4, size, color, 2)

    def wire(self, points, p, color, width=4):
        self.line(points, color, width, .25)
        i = round(p * (len(points) - 1))
        if i:
            self.line(points[:i + 1], color, width)
        x, y = points[i]
        self.glow(x, y, 58, color, .43)
        self.dot(x, y, width + 4, WHITE)


@lru_cache(None)
def background(accent):
    surface = cairo.ImageSurface(cairo.FORMAT_RGB24, W, H)
    d = Canvas(surface)
    d.ink(gradient((0, H), (W, 0), '061014', '0A1F22', '0E262B'))
    d.paint()
    d.glow(1450, 425, 930, accent, .17)
    d.glow(120, 1020, 780, '299783', .13)
    for x in range(888, W, 42):
        for y in range(0, H, 42):
            d.dot(x, y, 1.5, MUTED, .18 * min((x - 888) / 300, 1))
    return surface


def route(x, y, end_x, end_y):
    """A horizontal path with a smooth change of lane in the middle."""
    return [(x + (end_x - x) * i / 120, y + (end_y - y) * ease(i, 24, 72))
            for i in range(121)]


def emblem(d, t):
    """Isometric glass plates, with traces running into the forge-bot mark."""
    d.save()
    d.translate(1390, 546)
    d.transform(cairo.Matrix(.87, .48, -.87, .48, 0, 0))
    colors = [AQUA, LIME, IRIS]
    for side in [-1, 1]:
        for row, color in enumerate(colors):
            y = (row - 1) * 93
            path = route(-side * 850, y * 2, 0, y)
            if side == 1:
                path.reverse()
            d.line(path, color, 24, .065)
            d.wire(path, (t * .3 + .31 * row + .4 * side) % 1, color, 5)
            for x in [310, 555]:
                d.dot(-side * x, y * (1 + ease(x, 170, 510)), 11, INK)
        d.rotate(pi / 2)
    d.restore()

    # Separate the plates along the vertical axis so the layers have parallax.
    for i, color in enumerate(colors):
        d.save()
        spread = 102 + 28 * ease(t, 0, 1.2) + 8 * sin(t * 1.5)
        d.translate(1390, 588 - i * spread)
        d.transform(cairo.Matrix(.87, .48, -.87, .48, 0, 0))
        d.glow(0, 0, 520, color, .28)
        for z in range(38, 0, -3):
            fill = gradient((-215, 215), (215, -215), '113134', '254E56', '173739',
                            '4F7071', '112932', '29505A', '152830')
            d.rect(-211 + z, -211 + z, 422, 422, fill, 58)
        d.rect(-211 + 8, -211 + 8, 422, 422, color, 58)
        face = gradient((-210, 210), (210, -210), '23464C', '0C2328', '36696C')
        if i == 2:
            face = gradient((-210, 210), (210, -210), AQUA, LIME, 'E6FFAB')
        d.rect(-211, -211, 422, 422, face, 58, WHITE if i == 2 else color)
        if i == 2:
            d.rotate(-pi / 4)
            d.text(0, -16, 'f.', 310, INK, True, align='center')
        else:
            for x in range(8):
                d.dot(186 - x * 15, 184, 4, color)
        d.restore()
