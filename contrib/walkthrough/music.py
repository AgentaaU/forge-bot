"""Synthesize the tour's instrumental score from notes, without sampled audio."""
from math import tau
import wave

import numpy as np


def compose(path, seconds):
    rate = 44100
    mix = np.zeros((seconds * rate, 2), dtype=np.float32)

    def play(at, signal, volume, pan=0):
        start = round(at * rate)
        clip = mix[start:start + len(signal)]
        clip[:, 0] += signal[:len(clip)] * volume * (1 - pan)
        clip[:, 1] += signal[:len(clip)] * volume * (1 + pan)

    def keys(at, note, volume, decay, pan=0):
        t = np.arange(round(4 * decay * rate)) / rate
        phase = tau * 440 * 2 ** ((note - 69) / 12) * t
        bell = np.sin(phase + .39 * np.sin(2 * phase) * np.exp(-8 * t))
        warm = .15 * np.sin(phase * 1.003) + .12 * np.sin(2 * phase)
        envelope = (1 - np.exp(-160 * t)) * np.exp(-t / decay)
        envelope[-1200:] *= np.linspace(1, 0, 1200)
        play(at, (bell + warm) * envelope, volume, pan)

    # Two seconds per bar at 120 bpm. Leave space between phrases for the UI.
    chords = [(38, 57, 61, 64, 66), (45, 57, 59, 61, 64),
              (35, 54, 57, 61, 62), (43, 55, 59, 62, 66)]
    phrases = [(0, 1, 2, 3), (2, 1, 3, 0), (3, 0, 2, 1), (0, 3, 1, 0)]
    t = np.arange(rate // 2) / rate
    kick = np.sin(tau * 52 * t + 6 * (1 - np.exp(-55 * t))) * np.exp(-14 * t)
    noise = np.random.default_rng(42).standard_normal(len(t))
    brush = np.diff(noise, prepend=0) * np.exp(-62 * t)
    for bar in range(seconds // 2 - 1):
        at = bar * 2
        phrase = phrases[(bar // 8) % 4]
        chord = chords[phrase[(bar // 2) % 4]] if at < seconds - 6 else chords[0]
        if bar % 2 == 0 or at == seconds - 6:
            for i, note in enumerate(chord[1:]):
                keys(at + i * .036, note, .066, 1.45, (i - 1.5) * .24)
        keys(at, chord[0], .14, .62)
        if bar % 4 != 3:
            for i, delay in enumerate([.25, .75, 1.5]):
                note = chord[1 + (bar + i) % 4]
                keys(at + delay, note + 12, .036, .32, (-1) ** i * .36)
        if 6 <= at < seconds - 6 and bar % 16 not in (0, 1):
            play(at, kick, .19)
            play(at + 1.25, kick, .105)
            play(at + 1, brush, .037, -.13)
            for beat in range(4):
                play(at + beat / 2 + .25, brush, .009, .38)
    for delay, gain in [(.375, .15), (.75, .08)]:
        n = round(rate * delay)
        mix[n:] += gain * mix[:-n, ::-1]
    mix[:rate] *= np.linspace(0, 1, rate)[:, None]
    mix[-rate * 5:] *= np.linspace(1, 0, rate * 5)[:, None]
    with wave.open(str(path), 'wb') as wav:
        wav.setparams((2, 2, rate, 0, 'NONE', ''))
        wav.writeframes((mix * (21500 / np.abs(mix).max())).astype('<i2').tobytes())
