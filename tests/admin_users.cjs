// Run with Playwright installed: node --test tests/admin_users.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright');

test('create a bot-wide reviewer and retry on a conflict', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        const html = fs.readFileSync('web/admin.html', 'utf8')
            .replace('{provisioning}', '').replaceAll('{repository}', 'owner/repo')
            .replaceAll('{{', '{').replaceAll('}}', '}');
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: html }));
        const requests = [];
        await page.route('**/admin/users', route => {
            requests.push(route.request().postDataJSON());
            return route.fulfill(requests.length === 1
                ? { status: 409, body: 'Login taken' } : { status: 204 });
        });
        await page.goto('http://admin.test/admin');
        page.on('dialog', dialog => dialog.accept());
        await page.getByLabel('Forgejo login').fill('new-bot');
        await page.getByLabel('Email').fill('bot@example.org');
        await page.getByLabel('Linux username').fill('new_bot');
        const submit = page.getByRole('button', { name: 'Create agent user' });
        await submit.click();
        await page.getByText('Login taken').waitFor();
        await page.getByLabel('Forgejo login').fill('other-bot');
        await submit.click();
        await page.getByText(/Created other-bot/).waitFor();
        assert.deepEqual(requests[1], {
            login: 'other-bot', email: 'bot@example.org', host_user: 'new_bot'
        });
        assert.equal(await page.getByLabel('Email').inputValue(), '');
    } finally {
        await browser.close();
    }
});
