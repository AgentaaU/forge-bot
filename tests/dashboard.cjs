// Run with Playwright installed: node --test tests/dashboard.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium, firefox } = require('playwright');

const asset = name => fs.readFileSync('web/' + name, 'utf8');

for (const engine of [chromium, firefox]) {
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
