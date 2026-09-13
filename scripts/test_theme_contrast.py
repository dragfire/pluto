"""Exercise the generator as a command, including its emitted studio data.

Run with `python3 -m unittest discover -s scripts -p 'test_theme_contrast.py'`.
"""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


def contrast(a, b):
    def luminance(color):
        channels = [int(color[i:i + 2], 16) / 255 for i in (1, 3, 5)]
        linear = [v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4 for v in channels]
        return sum(v * w for v, w in zip(linear, (0.2126, 0.7152, 0.0722)))
    lo, hi = sorted((luminance(a), luminance(b)))
    return (hi + 0.05) / (lo + 0.05)


class ThemeContrastCommandTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for directory in ('scripts', 'docs', 'pluto-tui/themes'):
            (self.root / directory).mkdir(parents=True)
        files = ['scripts/theme_contrast.py', 'pluto-tui/theme-backgrounds.json',
                 'docs/pluto-theme-studio.html', 'docs/pluto-statusline-studio.html']
        files += [str(p.relative_to(ROOT)) for p in (ROOT / 'pluto-tui/themes').glob('*.json')]
        for file in files:
            shutil.copyfile(ROOT / file, self.root / file)

    def run_generator(self, flag, success=True):
        result = subprocess.run([sys.executable, str(self.root / 'scripts/theme_contrast.py'), flag],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        return result

    def test_write_corrects_every_role_against_its_background_and_is_repeatable(self):
        # Drive every role, including the last one, below contrast. This catches
        # truncated iteration as well as using the wrong reference background.
        backgrounds = json.loads((self.root / 'pluto-tui/theme-backgrounds.json').read_text())
        for path in (self.root / 'pluto-tui/themes').glob('*.json'):
            palette = json.loads(path.read_text())
            color = '#888888' if palette['name'] in ('Ember Dark', 'Catppuccin Mocha', 'Gruvbox Dark', 'Kanagawa Wave', 'Solarized Dark') else '#777777'
            palette['colors'] = dict.fromkeys(palette['colors'], color)
            path.write_text(json.dumps(palette))
        self.run_generator('--write')
        for path in (self.root / 'pluto-tui/themes').glob('*.json'):
            palette = json.loads(path.read_text())
            for role, color in palette['colors'].items():
                with self.subTest(theme=palette['name'], role=role):
                    self.assertGreaterEqual(contrast(color, backgrounds[palette['name']]), 4.5)
            background = backgrounds[palette['name']]
            self.assertGreater(contrast(palette['colors']['foreground'], background),
                               1.3 * contrast(palette['colors']['muted'], background))
        self.run_generator('--check')

    def test_missing_or_invalid_background_is_rejected(self):
        path = self.root / 'pluto-tui/theme-backgrounds.json'
        backgrounds = json.loads(path.read_text())
        backgrounds.pop('Ember Light')
        path.write_text(json.dumps(backgrounds))
        result = self.run_generator('--write', success=False)
        self.assertIn('cover exactly', result.stderr)
        backgrounds['Ember Light'] = '#xyzxyz'
        path.write_text(json.dumps(backgrounds))
        result = self.run_generator('--write', success=False)
        self.assertIn('invalid reference background for Ember Light', result.stderr)

    def test_check_detects_and_write_repairs_studio_background_drift(self):
        for name in ('pluto-theme-studio.html', 'pluto-statusline-studio.html'):
            path = self.root / 'docs' / name
            path.write_text(path.read_text().replace('"Ember Light": "#FBF3E8",', ''))
        self.run_generator('--check', success=False)
        self.run_generator('--write')
        self.run_generator('--check')
        for name in ('pluto-theme-studio.html', 'pluto-statusline-studio.html'):
            self.assertIn('"Ember Light": "#FBF3E8"', (self.root / 'docs' / name).read_text())
