// Run with Playwright installed: node --test tests/dashboard.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium, firefox } = require('playwright');

const asset = name => fs.readFileSync('web/' + name, 'utf8');

const node = (number, targets, title, agents = '') => asset('dependency-node.html')
    .replaceAll('{number}', number).replace('{targets}', targets)
    .replace('{agents}', agents)
    .replace('{depends}', targets && 'Depends on ' + targets.replace(' ', ', '))
    .replaceAll('{state}', number === 4 ? 'closed' : 'open')
    .replace('{title}', title).replace('{location}', 'https://forge.test/o/r/issues/' + number)
    .replace('{current}', number === 2 ? ' aria-current="true"' : '');
const row = (...nodes) => '<div class="dependency-row">' + nodes.join('') + '</div>';

async function renderGraph(page, cards) {
    await page.goto('about:blank');
    await page.setContent(asset('dependencies.html')
        .replace('<link rel="stylesheet" href="/dashboard.css">',
            '<style>' + asset('dashboard.css') + '</style>')
        .replaceAll('{repository}', 'o/r').replace('{message}', '').replace('{query}', 'key=test')
        .replace('{cards}', cards).replace('{script}', () => asset('dependencies.js')));
    await page.waitForSelector('svg g path', { state: 'attached' });
}

for (const engine of [chromium, firefox]) {
    test(engine.name() + ' shows live activity in the browser timezone at the event date', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage({ timezoneId: 'America/New_York', locale: 'en-GB' });
            const output = '[<time datetime="2026-01-01T01:02:03Z">09:02:03 +08:00</time>] Command started\n' +
                '[<time datetime="2026-07-01T01:02:03Z">09:02:03 +08:00</time>] Command finished\n' +
                '[06:58:06 UTC] quoted output &lt;script&gt;';
            await page.setContent(asset('details-live.html').replace('{}', output)
                .replace('{script}', () => asset('details-live.js')));
            assert.equal(await page.locator('.live-output').textContent(),
                '[20:02:03] Command started\n[21:02:03] Command finished\n[06:58:06 UTC] quoted output <script>');
        } finally {
            await browser.close();
        }
    });

    test(engine.name() + ' narrow dashboard keeps empty states and settings in view', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage({
                viewport: { width: 320, height: 640 }, colorScheme: 'dark', javaScriptEnabled: false,
            });
            const render = async html => {
                await page.setContent(html.replace('<link rel="stylesheet" href="/dashboard.css">',
                    '<style>' + asset('dashboard.css') + '</style>'));
                assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 320);
            };
            const fits = selector => page.locator(selector).evaluateAll(nodes =>
                nodes.length > 0 && nodes.every(node => {
                    const { left, width, right } = node.getBoundingClientRect();
                    return width > 0 && left >= 0 && right <= innerWidth;
                }));

            await render(asset('index.html').replace('{commit}', 'a'.repeat(40))
                .replace('{agents}', 'a'.repeat(80)));
            assert.ok(await fits('.home a'));
            await render(asset('status.html').replace('{rows}',
                asset('status-empty.html').replace('{message}', 'No threads yet.')));
            assert.ok(await fits('.empty td'));
            assert.ok(await fits('.sections a'));

            const user = asset('admin-user-row.html').replaceAll('{user}', 'alice')
                .replace('{effort_disabled}', '').replace('{model_options}',
                    '<option>' + 'long-model-name'.repeat(8) + '</option>');
            await render(asset('admin.html').replace('{user_rows}', user)
                .replace('{rows}', '').replace('{thread_rows}', ''));
            assert.equal(await page.locator('#user-settings select').count(), 3);
            assert.ok(await fits('#user-settings select, button[data-user]'));
        } finally {
            await browser.close();
        }
    });

    test(engine.name() + ' dependency graph keeps the thread, arrow direction and keyboard order', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            const query = 'key=user%3Adefault%3Aforgejo%3Ao%2Fr%3Aissue%3A2';
            const details = '/status/details?' + query;
            const graph = '/status/dependencies?' + query;
            const agents = 'Running · @' + 'worker'.repeat(10) + ' (codex), @reviewer (pi-rpc)';
            const cards = row(node(1, '#2 #3', 'Ship the dashboard')) +
                row(node(2, '#4', 'Test ' + 'LongTitle'.repeat(10), agents), node(3, '#4', 'Update docs')) +
                row(node(4, '', 'Prepare data'));
            const pages = {
                '/status': asset('status.html').replace('{rows}', asset('status-row.html')
                    .replace('{details_url}', details)).replace('{table_scroll_script}', ''),
                [details]: asset('details.html').replace('{query}', query).replace('{refresh}', '')
                    .replaceAll('{title}', 'o/r #2').replace('{runs}', ''),
                [graph]: asset('dependencies.html').replace('{query}', query).replace('{cards}', cards)
                    .replaceAll('{repository}', 'o/r').replace('{message}', '')
                    .replace('{script}', () => asset('dependencies.js')),
            };
            await page.route('http://dashboard.test/**', route => {
                const { pathname, search } = new URL(route.request().url());
                return pathname === '/dashboard.css'
                    ? route.fulfill({ contentType: 'text/css', body: asset('dashboard.css') })
                    : route.fulfill({ contentType: 'text/html', body: pages[pathname + search] });
            });
            for (const width of [1280, 320]) {
                await page.setViewportSize({ width, height: 800 });
                for (const colorScheme of ['light', 'dark']) {
                    await page.emulateMedia({ colorScheme });
                    await page.goto('http://dashboard.test/status');
                    await page.getByText('View', { exact: true }).click();
                    await page.getByRole('link', { name: 'Dependency graph' }).press('Enter');
                    await page.waitForURL('http://dashboard.test' + graph);
                    await page.waitForSelector('svg g path', { state: 'attached' });
                    assert.deepEqual(await page.locator('.dependency-node .state').allTextContents(),
                        ['open', 'open', 'open', 'closed']);
                    assert.deepEqual(await page.locator('.dependency-node .agents:visible').allTextContents(),
                        [agents]);
                    const edges = await page.locator('svg g path').evaluateAll(paths => {
                        const nodes = [...document.querySelectorAll('.dependency-node')];
                        return paths.map(path => {
                            const origin = path.ownerSVGElement.getBoundingClientRect();
                            const endpoint = start => {
                                const p = path.getPointAtLength(start ? 0 : path.getTotalLength());
                                return nodes.find(node => {
                                    const r = node.getBoundingClientRect();
                                    return r.left < origin.left + p.x && origin.left + p.x < r.right &&
                                        Math.abs(origin.top + p.y - (start ? r.bottom : r.top)) < 1;
                                })?.id;
                            };
                            return [endpoint(true), endpoint(false)];
                        });
                    });
                    assert.deepEqual(edges, [['issue-1', 'issue-2'], ['issue-1', 'issue-3'],
                        ['issue-2', 'issue-4'], ['issue-3', 'issue-4']]);
                    assert.ok(await page.locator('.dependency-node').evaluateAll(nodes =>
                        document.documentElement.scrollWidth === innerWidth && nodes.every(node =>
                            node.getBoundingClientRect().right <= innerWidth && node.scrollWidth <= node.clientWidth)));
                    const back = page.getByRole('link', { name: 'Back to details' });
                    await back.focus();
                    await page.keyboard.press('Tab');
                    for (let n = 1; n <= 4; n++) {
                        await page.keyboard.press('Tab');
                        assert.equal(await page.evaluate(() => document.activeElement.id), 'issue-' + n);
                    }
                    await back.press('Enter');
                    await page.waitForURL('http://dashboard.test' + details);
                }
            }
        } finally {
            await browser.close();
        }
    });

    test(engine.name() + ' skip edges have distinct routes and arrowheads', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            for (const width of [320, 1280]) {
                await page.setViewportSize({ width, height: 800 });
                for (const [a, b] of [[4, 5], [5, 4]]) {
                    const cards = [`#2 #${a}`, `#3 #${b}`, '#4', '#5', '']
                        .map((targets, i) => row(node(i + 1, targets, 'Step ' + (i + 1)))).join('');
                    await renderGraph(page, cards);
                    const edges = await page.locator('svg g path').evaluateAll(paths => {
                        const origin = paths[0].ownerSVGElement.getBoundingClientRect();
                        const boxes = [...document.querySelectorAll('.dependency-node')]
                            .map(node => node.getBoundingClientRect());
                        return paths.map(path => {
                            const length = path.getTotalLength();
                            const start = path.getPointAtLength(0);
                            const end = path.getPointAtLength(length);
                            const from = boxes.findIndex(r => Math.abs(r.bottom - origin.top - start.y) < 1) + 1;
                            const to = boxes.findIndex(r => Math.abs(r.top - origin.top - end.y) < 1) + 1;
                            const middle = path.getPointAtLength(length / 2);
                            return { from, to, start: start.x, end: end.x, middle: middle.x };
                        });
                    });
                    assert.deepEqual(edges.map(e => [e.from, e.to]),
                        [[1, 2], [1, a], [2, 3], [2, b], [3, 4], [4, 5]]);
                    const skips = edges.filter(e => e.to > e.from + 1);
                    assert.ok(Math.abs(skips[0].middle - skips[1].middle) >= 10);
                    for (const skip of skips) {
                        const outgoing = edges.find(e => e !== skip && e.from === skip.from);
                        const incoming = edges.find(e => e !== skip && e.to === skip.to);
                        assert.ok(Math.abs(skip.start - outgoing.start) >= 12);
                        assert.ok(Math.abs(skip.end - incoming.end) >= 12);
                    }
                    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
                }
            }
        } finally {
            await browser.close();
        }
    });

    test(engine.name() + ' dense dependency rows keep horizontal lines apart', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            // The graph from #545 has six side routes leaving one card, and routes
            // from opposite sides arriving at different cards in the same row.
            const cards = row(node(14, '#15 #16 #17 #18 #19 #20 #21', 'Parent')) +
                row(node(21, '#20', 'Finish')) +
                row(node(20, '#15 #16 #17 #18 #19', 'Compare')) +
                row(node(18, '', 'Test'), node(19, '#15 #16 #17', 'Integrate')) +
                row(node(16, '#15', 'First'), node(17, '#15', 'Second')) +
                row(node(15, '', 'Prepare'));
            for (const width of [320, 1280]) {
                await page.setViewportSize({ width, height: 800 });
                await renderGraph(page, cards);
                const runs = await page.locator('svg g path').evaluateAll(paths => {
                    const runs = [];
                    for (const path of paths) {
                        const length = path.getTotalLength();
                        let last = path.getPointAtLength(0);
                        for (let d = 4; d < length; d += 4) {
                            const point = path.getPointAtLength(d);
                            if (Math.abs(point.y - last.y) < .001) {
                                const run = runs.at(-1);
                                if (run?.end === last) run.end = point;
                                else runs.push({ start: last, end: point });
                            }
                            last = point;
                        }
                    }
                    return runs.map(({ start, end }) => ({
                        left: Math.min(start.x, end.x), right: Math.max(start.x, end.x), y: start.y,
                    }));
                });
                assert.equal(runs.length, 20); // Two turns for each of ten non-adjacent edges.
                for (const a of runs) {
                    for (const b of runs) {
                        if (a !== b && a.left < b.right && b.left < a.right) {
                            assert.ok(Math.abs(a.y - b.y) >= 10, `lines overlap at ${a.y} and ${b.y}`);
                        }
                    }
                }
            }
        } finally {
            await browser.close();
        }
    });

    test(engine.name() + ' inbox ticks without repeating live announcements', async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            const html = asset('notifications.html')
                .replace('{options}', '<option value="sample">sample</option>')
                .replace('{PAGE_SCRIPT}', () => asset('notifications.js'));
            await page.route('**/notifications', route => route.fulfill({ contentType: 'text/html', body: html }));
            await page.route('**/dashboard.css', route => route.fulfill({ contentType: 'text/css', body: asset('dashboard.css') }));
            await page.route('**/notifications/push', route => route.fulfill({ json: { transport: 'polling' } }));
            await page.route('**/notifications.json?*', route => route.fulfill({
                json: { generation: 'one', notifications: [] },
            }));
            await page.clock.install();
            await page.goto('http://dashboard.test/notifications');
            await page.getByText(/Watching sample/).waitFor();
            await page.evaluate(() => {
                window.announcements = [];
                const observer = new MutationObserver(records => {
                    for (const record of records) window.announcements.push(record.target.textContent);
                });
                for (const region of document.querySelectorAll('[role=status], [role=alert], [aria-live]')) {
                    observer.observe(region, { childList: true, characterData: true, subtree: true });
                }
            });
            for (let i = 0; i < 2; i++) {
                const previous = await page.locator('#status').textContent();
                await page.clock.fastForward(5000);
                await page.waitForFunction(before => document.getElementById('status').textContent !== before, previous);
            }
            assert.deepEqual(await page.evaluate(() => window.announcements), []);

            await page.evaluate(() => {
                setDeliveryStatus('Delivery failed');
                setDeliveryStatus('Delivery failed');
            });
            assert.deepEqual(await page.evaluate(() => window.announcements), ['Delivery failed']);
        } finally {
            await browser.close();
        }
    });
}
