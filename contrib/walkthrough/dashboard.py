"""Render local dashboard templates with fictional shop data in headless Chromium."""
import os
from pathlib import Path
import shutil
import subprocess

import cairo

WEB = Path(__file__).resolve().parents[2] / 'web'


def markup(template, **values):
    html = (WEB / f'{template}.html').read_text().split('<script>')[0]
    for key, value in values.items():
        html = html.replace('{' + key + '}', str(value))
    return html


def examples():
    rows = ''
    for number, state, agent, worker in [
        (42, 'running', 'codex', 1), (71, 'running', 'pi-rpc', 2),
        (85, 'queued', 'claude', '—'), (36, 'idle', 'agy', '—'),
    ]:
        link = markup('status-thread', location='#', repository='acme/shop',
                      number=f'#{number}', kind='Issue')
        rows += markup('status-row', state=state, label=state, thread_cell=link,
                       details_url='#', repository='acme/shop', number=number,
                       worker=worker, agent=agent, model='—', effort='—', cache='—',
                       queued=int(state == 'queued'), runs=int(state != 'queued'),
                       updated='just now', last='—')
    yield 'status', markup('status', scope='Threads', count=4, running=2, queued=1,
                           idle=1, rows=rows, query='', clear='')
    live = markup('details-live').replace('{}', 'Checking the $50 threshold…\nBoth shipping tests passed.')
    run = markup('details-run', number=1, agent='codex', result='running',
                 started='10:32 UTC', finished='—', cache='—', message='Fix the shipping rule.',
                 summary='In progress', live=live)
    yield 'details', markup('details', title='acme/shop #42', refresh='', state='running',
                            count=1, location='#', runs=run)
    usage = '<tr><td>unknown</td><td>4</td><td>4</td><td>16,000</td><td>12,000</td><td>75%</td></tr>'
    yield 'statistics', markup('statistics', runs=4, prompt='16,000', cached='12,000',
                               rate='75%', models=usage, repositories='', threads='')
    rows = ''.join(markup('admin-row', ranked_attribute='', name=agent, availability=state,
                          priority=f'{i} <button>Move up</button> <button>Move down</button>')
                   for i, (agent, state) in enumerate([('codex', 'Available'), ('agy', 'Cooldown'),
                                                       ('pi-rpc', 'Available')], 1))
    yield 'admin', markup('admin', capacity='2 busy · 0 free · 1 queued', rows=rows, repository='',
                          thread_rows='', user_rows='', provisioning_error='')


def capture(directory):
    browser = os.environ.get('CHROMIUM') or shutil.which('chromium') or shutil.which('google-chrome')
    if not browser:
        cache = Path(os.environ.get('PLAYWRIGHT_BROWSERS_PATH', Path.home() / '.cache/ms-playwright'))
        browser = max(cache.glob('chromium-*/chrome-linux*/chrome'), default=None)
    if not browser:
        raise SystemExit('Set CHROMIUM to the path of your Chromium executable.')
    css = (WEB / 'dashboard.css').read_text()
    screens = {}
    for name, html in examples():
        source = directory / f'{name}.html'
        png = source.with_suffix('.png')
        source.write_text(html.replace('<link rel="stylesheet" href="/dashboard.css">',
                                       f'<style>{css}</style>'))
        result = subprocess.run([
            browser, '--headless', '--disable-gpu', '--disable-background-networking',
            f'--user-data-dir={directory / "profile"}', '--window-size=992,920',
            '--force-device-scale-factor=2', f'--screenshot={png}', source.as_uri(),
        ], capture_output=True, text=True, timeout=45)
        if result.returncode or not png.exists():
            raise SystemExit(result.stderr)
        screens[name] = cairo.ImageSurface.create_from_png(str(png))
    return screens
