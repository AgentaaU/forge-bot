// Run with Playwright installed: node --test tests/admin_users.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright');

function adminPage(error = '') {
    return fs.readFileSync('web/admin.html', 'utf8')
        .replaceAll('{install_disabled}', '').replace('{install_error}', '')
        .replace('{provisioning_error}', error).replaceAll('{repository}', 'owner/repo')
        .replaceAll('{{', '{').replaceAll('}}', '}');
}

test('create agent user explains missing setup before collecting account details', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        const error = 'Set FORGE_BOT_FORGEJO_ADMIN_TOKEN and restart forge-bot.';
        await page.route('**/admin', route => route.fulfill({
            contentType: 'text/html', body: adminPage(error)
        }));
        const requests = [];
        page.on('request', request => {
            if (request.method() === 'POST') requests.push(request.url());
        });
        await page.goto('http://admin.test/admin');
        const result = page.locator('#creation-result');
        assert.equal(await result.textContent(), '');
        await page.getByRole('button', { name: 'Create agent user' }).click();
        assert.equal(await result.textContent(), error);
        assert.deepEqual(requests, []);
    } finally {
        await browser.close();
    }
});

test('create accounts and retry on a conflict', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: adminPage() }));
        const requests = [];
        const config = '[users.other-bot]\nrole = "reviewer"\nhost_user = "new_bot"\ntoken = "secret"\n';
        await page.route('**/admin/users', route => {
            requests.push(route.request().postDataJSON());
            return route.fulfill(requests.length === 1
                ? { status: 409, body: 'Login taken' } : { status: 201, json: { config } });
        });
        await page.goto('http://admin.test/admin');
        page.on('dialog', dialog => dialog.accept());
        await page.getByLabel('Forgejo login').fill('new-bot');
        await page.getByLabel('Linux username').fill('new_bot');
        const submit = page.getByRole('button', { name: 'Create agent user' });
        await submit.click();
        await page.getByText('Login taken').waitFor();
        assert.equal(requests[0].email, '');
        await page.getByLabel('Email').fill('bot@example.org');
        await page.getByLabel('Forgejo login').fill('other-bot');
        await submit.click();
        await page.getByText(/Created other-bot.*before restarting/).waitFor();
        const snippet = page.locator('#creation-config');
        await snippet.waitFor();
        assert.equal(await snippet.textContent(), config);
        await page.getByRole('button', { name: 'Clear configuration' }).click();
        assert.equal(await snippet.textContent(), '');
        assert.deepEqual(requests[1], {
            login: 'other-bot', email: 'bot@example.org', host_user: 'new_bot'
        });
        assert.equal(await page.getByLabel('Email').inputValue(), '');
    } finally {
        await browser.close();
    }
});

test('blank Linux username creates only a Forgejo account', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: adminPage() }));
        const config = '[users.new-bot]\nrole = "reviewer"\nhost_user = ""\ntoken = "secret"\n';
        let request, confirmation;
        await page.route('**/admin/users', route => {
            request = route.request().postDataJSON();
            return route.fulfill({ status: 201, json: { config } });
        });
        await page.goto('http://admin.test/admin');
        page.on('dialog', dialog => {
            confirmation = dialog.message();
            return dialog.accept();
        });
        await page.getByLabel('Forgejo login').fill('new-bot');
        await page.getByRole('button', { name: 'Create agent user' }).click();
        await page.getByText(/Created new-bot.*Set host_user/).waitFor();
        assert.equal(confirmation, 'Create Forgejo user new-bot only?');
        assert.deepEqual(request, { login: 'new-bot', email: '', host_user: '' });
        assert.equal(await page.locator('#creation-config').textContent(), config);
    } finally {
        await browser.close();
    }
});

test('Pi login confirms the global change, clears the key and reports partial failures', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: adminPage() }));
        const requests = [];
        await page.route('**/admin/pi-login', route => {
            const request = route.request();
            assert.equal(request.method(), 'POST');
            assert.equal(request.headers()['content-type'], 'application/json');
            requests.push(request.postDataJSON());
            return route.fulfill(requests.length === 1
                ? { status: 500, json: { updated: ['worker'], failed: ['reviewer'] } }
                : { json: { updated: ['worker', 'reviewer'], failed: [] } });
        });
        await page.goto('http://admin.test/admin');
        const input = page.getByLabel('OpenAI API key');
        const submit = page.getByRole('button', { name: 'Log in to Pi for all agents' });
        assert.equal(await input.getAttribute('type'), 'password');
        page.once('dialog', dialog => dialog.dismiss());
        await input.fill('sk-test');
        await submit.click();
        assert.equal(await input.inputValue(), '');
        assert.deepEqual(requests, []);
        page.on('dialog', dialog => dialog.accept());
        await input.fill('sk-test');
        await submit.click();
        await page.getByText(/Saved for worker\. Failed for reviewer/).waitFor();
        assert.match(await page.locator('#pi-login-result').textContent(), /Python 3/);
        assert.equal(await input.inputValue(), '');
        await input.fill('sk-test-2');
        await submit.click();
        await page.getByText(/Saved for worker, reviewer/).waitFor();
        assert.deepEqual(requests, [{ api_key: 'sk-test' }, { api_key: 'sk-test-2' }]);
        assert.equal(await input.inputValue(), '');
        assert.ok(!(await page.content()).includes('sk-test'));
    } finally {
        await browser.close();
    }
});

test('Pi install or update confirms the package and global scope, then allows retrying failures', async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: adminPage() }));
        const requests = [];
        await page.route('**/admin/pi-install', route => {
            const request = route.request();
            assert.equal(request.method(), 'POST');
            assert.equal(request.headers()['content-type'], 'application/json');
            requests.push(request.postDataJSON());
            return route.fulfill(requests.length === 1
                ? { status: 500, json: { updated: ['worker'], failed: ['reviewer'] } }
                : { json: { updated: ['worker', 'reviewer'], failed: [] } });
        });
        await page.goto('http://admin.test/admin');
        const input = page.getByLabel('Package source');
        const submit = page.getByRole('button', { name: 'Install or update for all agents' });
        const source = 'npm:@example/pi-tools@1.0.0';
        await input.fill(' ' + source + ' ');
        page.once('dialog', dialog => {
            assert.ok(dialog.message().includes('Install or update ' + source + ' for all agent users across all repositories'));
            return dialog.dismiss();
        });
        await submit.click();
        await page.getByText('Install or update canceled.').waitFor();
        assert.deepEqual(requests, []);
        page.on('dialog', dialog => dialog.accept());
        await submit.click();
        await page.getByText(/Installed or updated .* for worker\. Failed for reviewer/).waitFor();
        assert.doesNotMatch(await page.locator('#pi-install-result').textContent(), /Python/);
        assert.equal((await input.inputValue()).trim(), source);
        await submit.click();
        await page.getByText(/Installed or updated .* for worker, reviewer/).waitFor();
        assert.deepEqual(requests, [{ source }, { source }]);
        assert.equal(await input.inputValue(), '');
    } finally {
        await browser.close();
    }
});
