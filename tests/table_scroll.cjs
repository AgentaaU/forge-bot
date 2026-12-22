// Run with Playwright installed: node --test tests/table_scroll.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium, firefox } = require('playwright');

for (const [pageName, columns, offsets] of [
    ['status', { rows: 14 }, [500]],
    ['statistics', { models: 6, agent_users: 6, repositories: 7, threads: 8 }, [150, 225, 300, 500]],
]) {
    for (const engine of [chromium, firefox]) {
        test(engine.name() + ' ' + pageName + ' retains each table offset on automatic refresh', async () => {
            const browser = await engine.launch();
            try {
                const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
                let html = fs.readFileSync('web/' + pageName + '.html', 'utf8')
                    .replace('{table_scroll_script}', () => fs.readFileSync('web/table-scroll.js', 'utf8'))
                    .replace('content="60"', 'content="2"');
                for (const [slot, count] of Object.entries(columns)) {
                    const row = '<tr>' + '<td>long_repository_identifier</td>'.repeat(count) + '</tr>';
                    html = html.replace('{' + slot + '}', row);
                }
                await page.route('**/dashboard.css', route => route.fulfill({
                    contentType: 'text/css', body: fs.readFileSync('web/dashboard.css'),
                }));
                await page.route('**/' + pageName, route => route.fulfill({ contentType: 'text/html', body: html }));
                await page.goto('http://dashboard.test/' + pageName);
                const tables = page.locator('.table-scroll');
                const readOffsets = () => tables.evaluateAll(nodes => nodes.map(node => node.scrollLeft));
                await tables.evaluateAll((nodes, values) => {
                    nodes.forEach((node, index) => { node.scrollLeft = values[index]; });
                }, offsets);
                assert.deepEqual(await readOffsets(), offsets);
                await page.waitForEvent('load', { timeout: 25000 });
                assert.deepEqual(await readOffsets(), offsets);
                if (pageName === 'status') {
                    await page.waitForFunction(offset =>
                        document.querySelector('#status-scrollbar').scrollLeft === offset, offsets[0]);
                }
            } finally {
                await browser.close();
            }
        });
    }
}

test('status places the native scrollbar above the thread headers', async () => {
    const browser = await chromium.launch({ ignoreDefaultArgs: ['--hide-scrollbars'] });
    try {
        const page = await browser.newPage({ viewport: { width: 600, height: 800 }, javaScriptEnabled: false });
        await page.setContent(fs.readFileSync('web/status.html', 'utf8')
            .replace('<link rel="stylesheet" href="/dashboard.css">',
                '<style>' + fs.readFileSync('web/dashboard.css', 'utf8') + '</style>')
            .replace('{rows}', '<tr><td>Running</td></tr>'));
        const region = page.locator('#status-threads');
        const box = await region.boundingBox();
        const header = await region.locator('thead').boundingBox();
        const body = await region.locator('tbody').boundingBox();
        assert.ok(header.y > box.y + 1);
        assert.ok(body.y > header.y);
        assert.ok(Math.abs(body.y + body.height - (box.y + box.height)) <= 1);
    } finally {
        await browser.close();
    }
});

async function longStatusPage(t, engine, width = 600, extraCss = '') {
    const browser = await engine.launch({ ignoreDefaultArgs: ['--hide-scrollbars'] });
    t.after(() => browser.close());
    const page = await browser.newPage({ viewport: { width, height: 800 } });
    await page.setContent(fs.readFileSync('web/status.html', 'utf8')
        .replace('<link rel="stylesheet" href="/dashboard.css">',
            '<style>' + fs.readFileSync('web/dashboard.css', 'utf8') + extraCss + '</style>')
        .replace('{table_scroll_script}', () => fs.readFileSync('web/table-scroll.js', 'utf8'))
        .replace('{rows}', '<tr><td>Running</td></tr>'.repeat(60)));
    const region = page.locator('#status-threads');
    const bar = page.locator('#status-scrollbar');
    await bar.waitFor();
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    return { page, region, bar };
}

async function waitForRightEdge(page) {
    await page.waitForFunction(() => {
        const table = document.querySelector('#status-threads');
        const bar = document.querySelector('#status-scrollbar');
        // Firefox exposes fractional scrollLeft values but rounds both widths.
        return [table, bar].every(node => node.scrollLeft > 0 &&
            Math.abs(node.scrollWidth - node.clientWidth - node.scrollLeft) < 1);
    }, null, { timeout: 3000 });
}

for (const engine of [chromium, firefox]) {
    test(engine.name() + ' smooth scrolling reaches its target from either the table or the scrollbar', async t => {
        const { page, region, bar } = await longStatusPage(t, engine);
        for (const [source, offset] of [[region, 200], [bar, 0]]) {
            await source.evaluate((node, left) => node.scrollTo({ left, behavior: 'smooth' }), offset);
            await page.waitForFunction(left =>
                document.querySelector('#status-threads').scrollLeft === left &&
                document.querySelector('#status-scrollbar').scrollLeft === left, offset, { timeout: 3000 });
        }
    });

    test(engine.name() + ' widening the status table keeps both scroll positions at the right edge', async t => {
        const { page, region, bar } = await longStatusPage(t, engine);
        await region.evaluate(node => { node.scrollLeft = node.scrollWidth; });
        await waitForRightEdge(page);
        const oldWidth = await region.evaluate(node => node.scrollWidth);
        await page.setViewportSize({ width: 800, height: 800 });
        // Wait for the spacer to reflect the wider cell padding across the breakpoint.
        await page.waitForFunction(width => document.querySelector('#status-scrollbar').scrollWidth > width,
            oldWidth, { timeout: 3000 });
        await waitForRightEdge(page);
        assert.equal(await bar.evaluate(node => node.firstElementChild.style.width),
            await region.evaluate(node => node.scrollWidth + 'px'));
    });
}

async function assertWheelAndKeyboardSync({ page, region, bar }) {
    await bar.hover();
    await page.mouse.wheel(150, 0);
    await page.waitForFunction(() =>
        document.querySelector('#status-scrollbar').scrollLeft === 150 &&
        document.querySelector('#status-threads').scrollLeft === 150, null, { timeout: 3000 });

    await region.press('ArrowRight');
    await page.waitForFunction(() => {
        const left = document.querySelector('#status-threads').scrollLeft;
        return left > 150 && document.querySelector('#status-scrollbar').scrollLeft === left;
    }, null, { timeout: 3000 });
}

test('firefox keeps wheel and keyboard scrolling in sync when scrollbar widths round differently', async t => {
    const status = await longStatusPage(t, firefox, 620);
    const { page, region, bar } = status;
    // Force fractional overflow even on builds that round both widths identically at 620px.
    await page.addStyleTag({ content: '#status-scrollbar > div { transform: translateX(0.6px); }' });
    assert.notEqual(await bar.evaluate(node => node.scrollWidth), await region.evaluate(node => node.scrollWidth));
    await assertWheelAndKeyboardSync(status);
});

test('firefox measures the table after showing the scrollbar on a fresh load', async t => {
    // Change overflow on first reveal without resizing either observed box.
    const status = await longStatusPage(t, firefox, 820,
        '#status-scrollbar:not([hidden]) + #status-threads > table { transform: translateX(1px); }');
    assert.equal(await status.bar.evaluate(node => node.firstElementChild.style.width),
        await status.region.evaluate(node => node.scrollWidth + 'px'));
    await assertWheelAndKeyboardSync(status);
});

test('clicking the status scrollbar track finishes the native scroll at the last row', async t => {
    const { page, bar } = await longStatusPage(t, chromium);
    const box = await bar.boundingBox();
    await page.mouse.click(box.x + box.width - 40, box.y + box.height / 2);
    await waitForRightEdge(page);
});

test('status scrollbar stays usable at the last row and tracks the table after resizing', async t => {
    const { page, region, bar } = await longStatusPage(t, chromium);
    assert.ok((await region.locator('thead').boundingBox()).y < 0);
    const box = await bar.boundingBox();
    assert.ok(box && box.y === 0 && box.height > 1);

    // Drag the native thumb to the right edge while the last row is in view.
    await page.mouse.move(box.x + 30, box.y + box.height / 2);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width - 1, box.y + box.height / 2, { steps: 10 });
    await page.mouse.up();
    await waitForRightEdge(page);

    await page.setViewportSize({ width: 390, height: 800 });
    await region.evaluate(node => { node.scrollLeft = 150; });
    await page.waitForFunction(() => document.querySelector('#status-scrollbar').scrollLeft === 150);
    assert.deepEqual(await bar.evaluate(node => [node.clientWidth, node.scrollWidth]),
        await region.evaluate(node => [node.clientWidth, node.scrollWidth]));

    await region.locator('tbody').evaluate((body, empty) => { body.innerHTML = empty; },
        fs.readFileSync('web/status-empty.html', 'utf8'));
    await bar.waitFor({ state: 'hidden' });
});
