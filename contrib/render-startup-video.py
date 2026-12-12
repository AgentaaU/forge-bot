#!/usr/bin/env python3
"""Render the project tour and poster. See site/README.md for prerequisites."""
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory

import cairo
from PIL import Image

from walkthrough import scenes
from walkthrough.art import AQUA, EDGE, H, INK, IRIS, LIME, MUTED, PEACH, W, WHITE, Canvas, background, ease
from walkthrough.dashboard import capture
from walkthrough.music import compose

OUT = Path(__file__).resolve().parents[1] / 'site/media'
FPS = 30
# Each topic gets four bars of music. The opening and closing get three.
CHAPTERS = [
    ('', AQUA, scenes.cover),
    ('Workflow', LIME, scenes.issue),
    ('Workflow', AQUA, scenes.gateway),
    ('Workflow', IRIS, scenes.adapters),
    ('Workflow', LIME, scenes.patch),
    ('Workflow', AQUA, scenes.linked),
    ('Workflow', IRIS, scenes.review),
    ('Automation', LIME, scenes.scheduling),
    ('Automation', PEACH, scenes.capacity),
    ('Automation', IRIS, scenes.triggers),
    ('Dashboard', AQUA, scenes.monitor),
    ('Dashboard', LIME, scenes.stats),
    ('Dashboard', PEACH, scenes.admin),
    ('Dashboard', IRIS, scenes.roles),
    ('Notifications', PEACH, scenes.alerts),
    ('Emacs', IRIS, scenes.emacs),
    ('Setup', AQUA, scenes.deploy),
    ('', AQUA, scenes.cover),
]
DURATIONS = [8 if label else 6 for label, _, _ in CHAPTERS]


def frame(index, t, screens):
    chapter, accent, draw = CHAPTERS[index]
    image = cairo.ImageSurface(cairo.FORMAT_RGB24, W, H)
    d = Canvas(image)
    d.set_source_surface(background(accent))
    d.paint()
    if not chapter:
        draw(d, t, end=index > 0)
        return image

    d.rect(110, 58, 64, 64, accent, 16)
    d.text(142, 88, 'f.', 44, INK, True, align='center')
    d.text(198, 90, 'forge-bot', 43, WHITE, True)
    d.text(426, 90, '/   ' + chapter, 36, MUTED)
    d.text(1800, 90, f'{index:02}   /   {len(CHAPTERS) - 2}', 30, MUTED, mono=True, align='right')
    d.save()
    d.translate(0, 36 * (1 - ease(t, 0, .65)))
    if draw in (scenes.monitor, scenes.stats, scenes.admin):
        draw(d, t, screens)
    else:
        draw(d, t)
    d.restore()
    d.rect(110, 1001, 1690, 5, EDGE)
    progress = (index - 1 + t / DURATIONS[index]) / (len(CHAPTERS) - 2)
    d.rect(110, 1001, 1690 * progress, 5, accent)
    return image


def frames(screens):
    previous = None
    for index, seconds in enumerate(DURATIONS):
        for tick in range(seconds * FPS):
            t = tick / FPS
            image = frame(index, t, screens)
            if previous is not None and t < .36:
                d = Canvas(image)
                d.set_source_surface(previous)
                d.paint_with_alpha(1 - ease(t, 0, .36))
            yield image.get_data()
        previous = image


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory() as tmp:
        screens = capture(Path(tmp))
        opening = frame(0, 3, screens)
        poster = Image.frombytes('RGB', (W, H), opening.get_data(), 'raw', 'BGRX')
        video = Path(tmp) / 'startup.mp4'
        music = Path(tmp) / 'score.wav'
        compose(music, sum(DURATIONS))
        command = [
            'ffmpeg', '-y', '-loglevel', 'error', '-f', 'rawvideo', '-pixel_format', 'bgr0',
            '-video_size', f'{W}x{H}', '-framerate', str(FPS), '-i', '-',
            '-i', str(music), '-c:a', 'aac', '-b:a', '128k',
            '-c:v', 'libx264', '-preset', 'medium', '-crf', '19',
            '-profile:v', 'high', '-pix_fmt', 'yuv420p', '-g', str(2 * FPS),
            '-movflags', '+faststart', str(video),
        ]
        with subprocess.Popen(command, stdin=subprocess.PIPE) as proc:
            for data in frames(screens):
                proc.stdin.write(data)
        if proc.returncode:
            raise SystemExit('ffmpeg failed')
        if video.stat().st_size > 25 * 1024 * 1024:
            raise SystemExit('The MP4 exceeds the Workers KV limit. Increase -crf and render again.')
        shutil.copyfile(video, OUT / 'startup.mp4')
        poster.save(OUT / 'startup-poster.webp', quality=93, method=6)


if __name__ == '__main__':
    main()
