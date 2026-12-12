#!/usr/bin/env python3
"""Render the silent forge-bot walkthrough and poster with Pillow and ffmpeg."""
from functools import lru_cache
from math import cos, pi, sin
from pathlib import Path
import subprocess

from PIL import Image, ImageDraw, ImageFont

OUT = Path(__file__).resolve().parents[1] / 'site/media'
FONTS = Path('/usr/share/fonts/TTF')
WIDTH, HEIGHT, FPS = 1920, 1080, 30

INK = '#111b19'
PAPER = '#f7f8f2'
LIME = '#c7f178'
MINT = '#a0c9b7'
GREEN = '#216046'
LINE = '#d7ded3'
PANEL = '#1e312d'
EDGE = '#39534b'
CORAL = '#ff9c87'
LILAC = '#c9bcff'
SANS = 'FiraSans-Regular'
BOLD = 'FiraSans-Bold'
MONO = 'JetBrainsMono-Regular'
CODE = 'JetBrainsMono-Bold'


@lru_cache(None)
def font(face, size):
    # Keep the two characters in the Python >= operator distinct.
    layout = ImageFont.Layout.BASIC if face in (MONO, CODE) else None
    return ImageFont.truetype(FONTS / f'{face}.ttf', size, layout_engine=layout)


def label(d, x, y, text, size, color, face=SANS, anchor='lm'):
    d.text((x, y), text, color, font=font(face, size), anchor=anchor)


def box(d, x, y, right, bottom, fill, radius=32, outline=None):
    d.rounded_rectangle((x, y, right, bottom), radius, fill, outline, width=2)


def phase(t, start, end):
    return min(1, max(0, (t - start) / (end - start)))


def ease(t, start, end):
    return (1 - cos(pi * phase(t, start, end))) / 2


def comment(d, y, text, t):
    value = '@agent ' + text
    typed = value[:round(len(value) * phase(t, 0, 1.25))]
    advance = d.textlength(' ', font=font(MONO, 46))
    label(d, 168, y, typed[:6], 46, GREEN, CODE)
    label(d, 168 + 6 * advance, y, typed[6:], 46, INK, MONO)
    if 0 <= t < 1.4:
        x = 172 + len(typed) * advance
        d.rectangle((x, y - 26, x + 4, y + 26), GREEN)


def check(d, x, y, color):
    d.line([(x - 15, y), (x - 4, y + 11), (x + 17, y - 12)], color, 7, joint='curve')


def mark(d, x, y, dark):
    box(d, x - 35, y - 35, x + 35, y + 35, LIME if dark else INK, 16)
    label(d, x, y, 'f.', 48, INK if dark else LIME, BOLD, 'mm')


def branch(d, x, y, color):
    """Pull request symbol centered at x, y."""
    d.line((x - 20, y - 17, x - 20, y + 17), color, 7)
    d.line([(x + 1, y - 23), (x + 20, y - 23), (x + 20, y + 17)], color, 7)
    d.polygon([(x - 7, y - 23), (x + 7, y - 37), (x + 7, y - 9)], color)
    for a, b in [(-20, -23), (-20, 23), (20, 23)]:
        d.ellipse((x + a - 10, y + b - 10, x + a + 10, y + b + 10), outline=color, width=6)


def header(d, dark, location):
    color = PAPER if dark else INK
    mark(d, 145, 112, dark)
    label(d, 204, 112, 'forge-bot', 50, color, BOLD)
    label(d, 1810, 112, location, 34, MINT if dark else GREEN, MONO, 'rm')


def cover(d, t, closing=False):
    header(d, True, 'Forgejo  /  GitHub  /  GitLab')
    # Draw a commit graph with a pulse travelling from the issue to the PR.
    for x in range(1100, 1811, 44):
        for y in range(248, 866, 44):
            d.ellipse((x - 2, y - 2, x + 2, y + 2), fill=EDGE)
    d.line((1160, 740, 1750, 740), EDGE, 10)
    d.ellipse((1728, 718, 1772, 762), INK, EDGE, 9)
    # Sample the straight and curved parts at roughly two-pixel intervals.
    angles = [i * pi / 156 for i in range(79)]
    path = ([(x, 740) for x in range(1160, 1350, 2)]
            + [(1350 + 100 * sin(a), 640 + 100 * cos(a)) for a in angles]
            + [(1450, y) for y in range(638, 502, -2)]
            + [(1550 - 100 * cos(a), 502 - 100 * sin(a)) for a in angles]
            + [(x, 402) for x in range(1552, 1722, 2)])
    d.line(path, GREEN, 12, joint='curve')
    index = round(ease(t, 0.25, 2.15) * (len(path) - 1))
    d.line(path[:index + 1], LIME, 12, joint='curve')
    cx, cy = path[index]
    d.ellipse((cx - 18, cy - 18, cx + 18, cy + 18), LIME)
    d.ellipse((1090, 670, 1230, 810), LILAC)
    d.ellipse((1123, 703, 1197, 777), outline=INK, width=9)
    d.ellipse((1150, 730, 1170, 750), INK)
    box(d, 1630, 312, 1810, 492, LIME if cx >= 1630 else PAPER, 44)
    branch(d, 1720, 402, INK)
    y = 410 + round(38 * (1 - ease(t, 0, 0.55)))
    box(d, 1060, y - 60, 1370, y + 60, PAPER, 30)
    d.polygon([(1110, y + 58), (1110, y + 96), (1150, y + 58)], PAPER)
    label(d, 1215, y, '@agent', 62, INK, CODE, 'mm')
    if closing:
        label(d, 110, 382, 'Try forge-bot.', 120, LIME, BOLD)
        label(d, 110, 528, 'Start with the deployment guide.', 52, PAPER)
        box(d, 110, 642, 984, 766, PANEL, 22, EDGE)
        label(d, 547, 704, 'github.com/AgentaaU/forge-bot', 44, LIME, CODE, 'mm')
    else:
        label(d, 110, 388, 'From issue', 128, PAPER, BOLD)
        label(d, 110, 534, 'to pull request.', 128, LIME, BOLD)
        label(d, 114, 708, 'Start a coding agent with a comment.', 50, PAPER)


def author(d, y, name):
    if name == 'forge-bot':
        mark(d, 203, y, False)
    else:
        fill = LILAC if name == 'You' else LIME
        d.ellipse((168, y - 35, 238, y + 35), fill)
        label(d, 203, y, name[0], 40, INK, BOLD, 'mm')
    label(d, 266, y, name, 43, INK, BOLD)


def thread(d, title, location='Issue #42'):
    header(d, False, f'acme/shop   /   {location}')
    label(d, 110, 283, title, 92, INK, BOLD)
    box(d, 110, 414, 1090, 892, 'white', outline=LINE)


def receipt(d, discount=0):
    box(d, 1130, 414, 1810, 892, INK)
    label(d, 1188, 498, 'Checkout', 50, PAPER, BOLD)
    # Parcel with folded flaps and tape.
    d.polygon([(1684, 484), (1718, 466), (1752, 484), (1718, 502)], LIME)
    d.polygon([(1684, 489), (1716, 506), (1716, 540), (1684, 522)], MINT)
    d.polygon([(1720, 506), (1752, 489), (1752, 522), (1720, 540)], GREEN)
    d.line((1700, 475, 1734, 493), INK, 5)
    d.line((1188, 565, 1752, 565), EDGE, 2)
    d.line((1188, 759, 1752, 759), EDGE, 2)
    shipping = 5 - discount
    for y, name, value, color in [
        (620, 'Subtotal', '$50.00', PAPER),
        (700, 'Shipping', f'${shipping:.2f}' if shipping else 'FREE', CORAL if shipping else LIME),
        (824, 'Total', f'${50 + shipping:.2f}', PAPER),
    ]:
        label(d, 1188, y, name, 46, color, BOLD if y == 824 else SANS)
        label(d, 1752, y, value, 46, color, CODE, 'rm')


def issue(d, t):
    thread(d, 'Shipping should be free at $50.')
    author(d, 493, 'Maintainer')
    label(d, 168, 588, 'Checkout still adds $5 for shipping.', 48, INK)
    d.line((168, 653, 1032, 653), LINE, 2)
    author(d, 730, 'You')
    comment(d, 818, 'Fix the shipping rule.', t - 1.3)
    receipt(d)


def gateway(d, t):
    header(d, True, 'acme/shop   /   Issue #42')
    label(d, 110, 283, 'forge-bot checks the request.', 92, PAPER, BOLD)
    for x, start in [(436, 0.25), (1056, 2.35)]:
        p = ease(t, start, start + 0.75)
        end = x + 428
        d.line((x, 556, end, 556), EDGE, 9)
        cx = x + round(428 * p)
        d.line((x, 556, cx, 556), LIME, 9)
        if 0 < p < 1:
            d.ellipse((cx - 18, 538, cx + 18, 574), LIME)
    for x, icon, name, start in [
        (340, '#42', 'Issue', 0), (960, 'f.', 'Gateway', 1), (1580, '>_', 'Coding agent', 3.1),
    ]:
        active = t >= start
        fill = (LILAC if x == 340 else LIME) if active else PANEL
        box(d, x - 96, 460, x + 96, 652, fill, 44)
        label(d, x, 556, icon, 98 if icon == 'f.' else 78, INK if active else MINT,
              BOLD if icon == 'f.' else CODE, 'mm')
        label(d, x, 739, name, 56, PAPER, BOLD, 'mm')
    label(d, 340, 823, 'New comment', 40, MINT, SANS, 'mm')
    for y, start, text in [(823, 1.2, 'Signature verified'), (880, 1.9, 'Access granted')]:
        if t >= start:
            check(d, 780, y, LIME)
            label(d, 820, y, text, 40, PAPER)
    if t >= 3.1:
        label(d, 1580, 823, 'Comment + URL', 40, LIME, SANS, 'mm')


def tests(d, t, review=False):
    box(d, 1130, 414, 1810, 892, INK, outline=EDGE)
    label(d, 1188, 498, 'Shipping tests', 50, PAPER, BOLD)
    d.line((1188, 565, 1752, 565), EDGE, 2)
    for i, amount in enumerate(['$50.00', '$50.01', '$49.99']):
        if i == 2 and (not review or t < 1.9):
            break
        y = 631 + i * 94
        passed = review or i > 0 or t >= 3.1
        label(d, 1188, y, amount, 46, PAPER, MONO)
        if (not review and 2.25 <= t < 3.1) or (i == 2 and t < 2.7):
            start = 1.9 if review else 2.25
            d.line((1188, y + 39, 1188 + 564 * ease(t, start, start + 0.8), y + 39), LIME, 4)
            label(d, 1752, y, 'Running', 42, MINT, MONO, 'rm')
        elif passed:
            check(d, 1578, y, LIME)
            label(d, 1752, y, 'PASS', 46, LIME, CODE, 'rm')
        else:
            label(d, 1752, y, 'FAIL', 46, CORAL, CODE, 'rm')


def patch(d, t):
    header(d, True, 'acme/shop   /   Issue #42')
    label(d, 110, 283, 'The agent fixes the cutoff.', 92, PAPER, BOLD)
    box(d, 110, 414, 1090, 892, PANEL, outline=EDGE)
    label(d, 168, 498, 'shipping.py', 44, MINT, CODE)
    d.line((168, 565, 1032, 565), EDGE, 2)
    label(d, 164, 631, '  def ships_free(total):', 49, PAPER, MONO)
    changed = t >= 1
    label(d, 164, 725, '-     return total > 50' if changed else '      return total > 50',
          49, CORAL if changed else PAPER, MONO)
    if t >= 1.55:
        line = '+     return total >= 50'
        box(d, 146, 779, 1054, 858, '#254a37', 14)
        label(d, 164, 819, line[:round(len(line) * phase(t, 1.55, 2.1))], 49, LIME, CODE)
    tests(d, t)


def reply(d, t):
    thread(d, 'The agent opens a pull request.')
    author(d, 506, 'forge-bot')
    label(d, 168, 609, 'Shipping is free at $50. Both tests pass.', 46, INK)
    if t >= 0.6:
        box(d, 168, 700, 1032, 823, LIME, 20)
        branch(d, 238, 762, INK)
        label(d, 304, 762, 'PR #43    Fix free shipping', 46, INK, BOLD)
    receipt(d, discount=round(5 * ease(t, 1.2, 1.95), 2))


def followup(d, t):
    thread(d, 'The linked PR keeps the context.', 'PR #43   /   Issue #42')
    author(d, 493, 'You')
    comment(d, 588, 'Test $49.99 too.', t - 0.35)
    if t >= 2.9:
        d.line((168, 653, 1032, 653), LINE, 2)
        author(d, 730, 'forge-bot')
        label(d, 168, 818, 'Test added. Shipping still costs $5.', 48, INK)
    tests(d, t, review=True)


def closing(d, t):
    cover(d, t, closing=True)


# Scene lengths are in seconds. Each scene uses its own local clock.
SCENES = [
    (cover, 3.5, INK),
    (issue, 5.5, PAPER),
    (gateway, 4.5, INK),
    (patch, 5, INK),
    (reply, 4.5, PAPER),
    (followup, 5.5, PAPER),
    (closing, 3.5, INK),
]


def frame(index, t, poster=False):
    draw, _, bg = SCENES[index]
    im = Image.new('RGB', (WIDTH, HEIGHT), bg)
    d = ImageDraw.Draw(im)
    draw(d, t)
    if not poster:
        # Ease the new content into place while the header stays anchored.
        if index and t < 0.3:
            offset = round(34 * (1 - ease(t, 0, 0.3)))
            im.paste(im.crop((0, 168, WIDTH, 930)), (0, 168 + offset))
        d.line((110, 984, 1810, 984), EDGE if bg == INK else LINE, 6)
        elapsed = sum(seconds for _, seconds, _ in SCENES[:index]) + t
        total = sum(seconds for _, seconds, _ in SCENES)
        d.line((110, 984, 110 + 1700 * elapsed / total, 984), LIME if bg == INK else GREEN, 6)
    return im


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    frame(0, 3, poster=True).save(OUT / 'startup-poster.webp', quality=92, method=6)
    command = [
        'ffmpeg', '-y', '-loglevel', 'error',
        '-f', 'rawvideo', '-pixel_format', 'rgb24',
        '-video_size', f'{WIDTH}x{HEIGHT}', '-framerate', str(FPS), '-i', '-',
        '-an', '-c:v', 'libx264', '-preset', 'slow', '-crf', '18',
        '-profile:v', 'high', '-pix_fmt', 'yuv420p',
        '-g', str(FPS), '-keyint_min', str(FPS), '-sc_threshold', '0',
        '-movflags', '+faststart', str(OUT / 'startup.mp4'),
    ]
    with subprocess.Popen(command, stdin=subprocess.PIPE) as proc:
        for index, (_, duration, _) in enumerate(SCENES):
            for tick in range(round(FPS * duration)):
                proc.stdin.write(frame(index, tick / FPS).tobytes())
    if proc.returncode:
        raise SystemExit('ffmpeg failed')


if __name__ == '__main__':
    main()
