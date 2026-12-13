#!/usr/bin/env python3
"""Build the connected Forge workspace landing page as one offline HTML file."""
import argparse
import base64
import os
import shutil
import re
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parent

def build(out, site_url):
    source = ROOT / 'src' / 'studio'
    html = (source / 'index.html').read_text()
    fonts = []
    for name, weight in [('Regular', 400), ('Medium', 500), ('SemiBold', 600)]:
        data = base64.b64encode((ROOT.parent / 'assets' / 'fonts' / ('Inter-' + name + '.subset.ttf')).read_bytes()).decode()
        fonts.append("@font-face{font-family:Inter;font-weight:" + str(weight) + ";font-display:swap;src:url(data:font/ttf;base64," + data + ") format('truetype')}")
    html = html.replace('/*@FONTS*/', '\n'.join(fonts)).replace('/*@STYLE*/', (source / 'style.css').read_text() + '\n' + (source / 'scroll.css').read_text()).replace('/*@SCRIPT*/', (source / 'app.js').read_text())
    svg = (ROOT / 'src/core/favicon.svg').read_text()
    html = html.replace('{{favicon}}', 'data:image/svg+xml,' + quote(svg, safe=''))
    html = html.replace('{{site_url}}', site_url.rstrip('/'))
    assert not re.search(r'/\*@|\{\{(favicon|site_url)', html), 'Unresolved build marker'
    assert 'Content-Security-Policy' in html
    assert not re.search(r'https?://', re.sub(r'<meta (property|name)="(og|twitter):[^>]*>', '', re.sub(r'data:[^\"\s]+', '', html))), 'External URL'
    assert not re.search(r'\bfetch\s*\(|XMLHttpRequest|WebSocket|<script\s+src', html), 'External dependency'
    assert len(html.encode()) < 1_000_000, 'Page exceeds one MB'
    out = Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    temporary = out.with_suffix('.tmp')
    temporary.write_text(html)
    temporary.replace(out)
    if out.parent.resolve() != ROOT:
        shutil.copyfile(ROOT / 'assets' / 'og.png', out.parent / 'og.png')
    print('Built ' + str(out) + ' (' + str(len(html.encode())) + ' bytes)')

if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--release', action='store_true', help='Compatibility flag; validation always runs')
    parser.add_argument('--out', default=str(ROOT / 'index.html'))
    parser.add_argument('--site-url', default=os.environ.get('URL') or 'https://github.com/pyANSH/pitlane', help='Public address for share links (Netlify sets URL)')
    args = parser.parse_args()
    build(args.out, args.site_url)
