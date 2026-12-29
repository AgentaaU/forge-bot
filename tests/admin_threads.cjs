// Run with Playwright installed: node --test tests/admin_threads.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright');

test('Admin confirms the displayed action and handles a stale queue', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        const row = fs.readFileSync('web/admin-thread-row.html', 'utf8');
        const rows = ['queued', 'running'].map(state => row
            .replace('{key}', 'thread-' + state).replace('{state}', state)
            .replace('{activity}', state)).join('');
        const html = fs.readFileSync('web/admin.html', 'utf8')
            .replace('{thread_rows}', rows).replaceAll('{{', '{').replaceAll('}}', '}');
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: html }));
        const requests = [];
        await page.route('**/admin/terminate-thread', route => {
            requests.push(route.request().postDataJSON());
            return route.fulfill({ status: requests.length === 1 ? 404 : 204 });
        });
        await page.goto('http://admin.test/admin');
        const queued = page.locator('button[data-state=queued]');
        const prompts = [];
        page.on('dialog', dialog => {
            prompts.push(dialog.message());
            return prompts.length === 1 ? dialog.dismiss() : dialog.accept();
        });
        await queued.click();
        assert.equal(requests.length, 0);
        await queued.click();
        await page.getByText(/Thread activity changed/).waitFor();
        assert.equal(await queued.isEnabled(), true);
        await queued.click();
        await page.getByText(/Cancelled queued mentions/).waitFor();
        assert.equal(await queued.isDisabled(), true);
        await page.locator('button[data-state=running]').click();
        await page.getByText(/Terminated the run/).waitFor();
        assert.match(prompts[0], /all queued mentions/);
        assert.match(prompts.at(-1), /running agent/);
        assert.deepEqual(requests, ['queued', 'queued', 'running'].map(state => ({
            key: 'thread-' + state, state
        })));
    } finally {
        await browser.close();
    }
});
