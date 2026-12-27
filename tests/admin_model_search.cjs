// Run with Playwright installed: node --test tests/admin_model_search.cjs
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright');

test('effort follows the model and adapter, and fast mode is scoped to Codex and Pi RPC', async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        const astra = 'openai-codex/gpt-6.3-astra';
        const other = 'openai-codex/gpt-6.2-astra';
        await page.route('**/admin/agent-models', route => route.fulfill({
            json: route.request().postDataJSON().agent === 'pi-rpc' ? {
                supported: true,
                models: [astra, other],
                reasoning_efforts: { '': ['medium', 'high'], [astra]: ['high', 'max', 'persistent'], [other]: ['high', 'max'] }
            } : {
                supported: true,
                models: ['sol', 'luna'],
                reasoning_efforts: { sol: ['high', 'max', 'ultra'], luna: ['high', 'max'] }
            }
        }));
        const row = fs.readFileSync('web/admin-user-row.html', 'utf8')
            .replaceAll('{user}', 'alice')
            .replace('{default_agent}', 'codex').replace('{fast_mode}', ' disabled')
            .replace('{agent_options}', '<option value="">Configured default (codex)</option><option selected value="claude" data-effort-levels="low medium high xhigh">Claude</option><option value="codex" data-effort-levels="low medium high xhigh max ultra">Codex</option><option value="pi-rpc" data-effort-levels="low medium high xhigh">Pi</option>')
            .replace('{model_options}', '<option value="">Agent default</option><option data-custom-model>Custom model…</option>')
            .replace('{effort_disabled}', '').replace('{effort_options}', '<option value="">Agent default</option>');
        const html = fs.readFileSync('web/admin.html', 'utf8')
            .replace('{user_rows}', row).replaceAll('{repository}', '')
            .replace('{rows}', '').replace('{thread_rows}', '').replace('{capacity}', '')
            .replaceAll('{{', '{').replaceAll('}}', '}');
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: html }));
        await page.goto('http://admin.test/admin');
        const agent = page.locator('select[data-user-agent]');
        const model = page.locator('select[data-model]');
        const effort = page.locator('select[data-effort]');
        const fast = page.getByRole('checkbox', { name: 'Fast mode for alice' });
        assert.equal(await fast.isDisabled(), true);
        await agent.selectOption('');
        assert.equal(await fast.isEnabled(), true);
        await agent.selectOption('codex');
        await fast.check();
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra']);
        await model.selectOption('sol');
        await effort.selectOption('ultra');
        await model.selectOption('luna');
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'high', 'max']);
        assert.equal(await effort.inputValue(), '');
        await effort.selectOption('max');
        let submitted;
        await page.route('**/admin/agent-settings', route => {
            submitted = route.request().postDataJSON();
            return route.fulfill({ status: 204 });
        });
        await page.getByRole('button', { name: 'Save persistently' }).click();
        await page.getByText('Saved persistently', { exact: false }).waitFor();
        assert.deepEqual(submitted, {
            user: 'alice', repository: '', agent: 'codex', model: 'luna', effort: 'max', fast_mode: true, persist: true
        });
        await fast.uncheck();
        assert.match(await page.locator('[data-save-status]').textContent(), /Unsaved changes/);
        await fast.check();
        assert.match(await page.locator('[data-save-status]').textContent(), /No unsaved changes/);
        await agent.selectOption('pi-rpc');
        assert.equal(await fast.isEnabled(), true);
        assert.equal(await fast.isChecked(), false);
        await fast.check();
        await model.selectOption(other);
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'high', 'max']);
        await effort.selectOption('max');
        await model.selectOption(astra);
        assert.equal(await effort.inputValue(), 'max');
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'high', 'max', 'persistent']);
        await effort.selectOption('persistent');
        await page.getByRole('button', { name: 'Save settings', exact: true }).click();
        await page.getByText('Saved for all repositories.', { exact: false }).waitFor();
        assert.deepEqual(submitted, {
            user: 'alice', repository: '', agent: 'pi-rpc', model: astra, effort: 'persistent', fast_mode: true
        });
        await model.selectOption(other);
        assert.equal(await effort.inputValue(), '');
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'high', 'max']);
        await model.selectOption('');
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'medium', 'high']);
        await agent.selectOption('claude');
        assert.equal(await fast.isDisabled(), true);
        assert.equal(await fast.isChecked(), false);
        assert.deepEqual(await effort.locator('option').allTextContents(), ['Agent default', 'low', 'medium', 'high', 'xhigh']);
        assert.equal(await effort.inputValue(), '');
    } finally {
        await browser.close();
    }
});

test('admin model search preserves choices and follows catalog and agent changes', async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        const errors = [];
        page.on('pageerror', error => errors.push(error.message));
        let count = 10;
        await page.route('**/admin/agent-models', route => route.fulfill({
            json: { supported: true, models: Array.from({ length: count }, (_, i) => `Model-${i}`) }
        }));
        const row = fs.readFileSync('web/admin-user-row.html', 'utf8')
            .replaceAll('{user}', 'alice')
            .replace('{agent_options}', '<option value="one">One</option><option value="two">Two</option>')
            .replace('{model_options}', '<option value="">Agent default</option><option data-custom-model>Custom model…</option>')
            .replace('{effort_disabled}', '').replace('{effort_options}', '<option value="">Agent default</option>');
        const html = fs.readFileSync('web/admin.html', 'utf8')
            .replace('{user_rows}', row + row.replaceAll('alice', 'bob'))
            .replaceAll('{repository}', '').replace('{rows}', '').replace('{thread_rows}', '')
            .replace('{capacity}', '').replaceAll('{{', '{').replaceAll('}}', '}');
        await page.route('**/admin', route => route.fulfill({ contentType: 'text/html', body: html }));
        await page.goto('http://admin.test/admin');
        const alice = page.locator('tr').filter({ has: page.locator('button[data-user="alice"]') });
        const search = alice.locator('input[type=search]');
        const select = alice.locator('select[data-model]');
        await page.waitForFunction(() => document.querySelector('select[data-model]').options.length === 12);
        assert.equal(await search.isVisible(), false, '10 models do not enable search');
        count = 11;
        await alice.locator('select[data-user-agent]').selectOption('two');
        await search.waitFor({ state: 'visible' });
        await select.selectOption('Model-2');
        await search.fill('  MODEL-10  ');
        assert.deepEqual(await select.locator('option').allTextContents(), ['Agent default', 'Model-2', 'Model-10', 'Custom model…']);
        assert.equal(await select.inputValue(), 'Model-2');
        assert.equal(await page.locator('select[data-model]').nth(1).locator('option').count(), 12, 'other user is independent');
        await search.fill('missing');
        assert.match(await alice.textContent(), /No matching models/);
        assert.equal(await select.inputValue(), 'Model-2');
        page.once('dialog', dialog => dialog.accept('my-custom'));
        await select.selectOption({ label: 'Custom model…' });
        assert.equal(await select.inputValue(), 'my-custom');
        await search.fill('');
        assert.equal(await select.locator('option').count(), 14, 'clearing restores every choice');
        await search.fill('Model-1');
        page.once('dialog', dialog => dialog.dismiss());
        await select.selectOption({ label: 'Custom model…' });
        assert.equal(await select.inputValue(), 'my-custom', 'cancel preserves previous selection');
        count = 3;
        await alice.locator('select[data-user-agent]').selectOption('one');
        await search.waitFor({ state: 'hidden' });
        await page.waitForFunction(() => document.querySelector('select[data-model]').options.length === 5);
        assert.equal(await search.inputValue(), '');
        assert.equal(await select.inputValue(), '');
        assert.deepEqual(await select.locator('option').allTextContents(), ['Agent default', 'Model-0', 'Model-1', 'Model-2', 'Custom model…']);
        assert.deepEqual(errors, []);
    } finally {
        await browser.close();
    }
});

test('admin saves report success without discarding other rows and warn about unsaved edits', async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        const errors = [];
        page.on('pageerror', error => errors.push(error.message));
        const model = 'openrouter/nvidia/nemotron-3-ultra-550b-a55b:free';
        const saved = {};
        let fail = false;
        let loads = 0;
        await page.route('**/admin/agent-models', route => route.fulfill({
            json: { supported: true, models: [model] }
        }));
        await page.route('**/admin/agent-settings', async route => {
            if (fail) return route.fulfill({ status: 500, body: 'failed to save repository settings' });
            const body = route.request().postDataJSON();
            assert.equal(body.repository, 'shylock/agent-earn-money');
            saved[body.user] = body;
            await route.fulfill({ status: 204 });
        });
        await page.route(/\/admin\?/, route => {
            loads++;
            const rows = ['alice', 'bob'].map(user => fs.readFileSync('web/admin-user-row.html', 'utf8')
                .replaceAll('{user}', user)
                .replace('{agent_options}', '<option value="pi-rpc" data-effort-levels="low medium high xhigh">pi-rpc</option>')
                .replace('{model_options}', `<option value="">Agent default</option><option value="${model}"${saved[user]?.model === model ? ' selected' : ''}>${model}</option><option data-custom-model>Custom model…</option>`)
                .replace('{effort_disabled}', '').replace('{effort_options}', '<option value="">Agent default</option><option value="high">high</option>')).join('');
            const html = fs.readFileSync('web/admin.html', 'utf8')
                .replace('{user_rows}', rows).replaceAll('{repository}', 'shylock/agent-earn-money')
                .replace('{rows}', '').replace('{thread_rows}', '').replace('{capacity}', '')
                .replaceAll('{{', '{').replaceAll('}}', '}');
            return route.fulfill({ contentType: 'text/html', body: html });
        });
        await page.goto('http://admin.test/admin?repository=shylock/agent-earn-money');
        const row = user => page.locator('tr').filter({ has: page.locator(`button[data-user="${user}"]`) });
        const alice = row('alice');
        const bob = row('bob');
        assert.equal(await alice.locator('button[data-persist]').isHidden(), true);
        const status = alice.locator('[data-save-status]');
        await alice.locator('select[data-model]').selectOption(model);
        await bob.locator('select[data-effort]').selectOption('high');
        await page.waitForFunction(() => document.querySelectorAll('tr[data-dirty="true"]').length === 2);
        assert.match(await status.textContent(), /Unsaved changes/);
        const wouldWarn = () => page.evaluate(() => {
            const event = new Event('beforeunload', { cancelable: true });
            window.dispatchEvent(event);
            return event.defaultPrevented;
        });
        assert.equal(await wouldWarn(), true);
        fail = true;
        await alice.locator('button[data-user]').click();
        await status.filter({ hasText: 'Save failed:' }).waitFor();
        assert.equal(await alice.getAttribute('data-dirty'), 'true');
        assert.equal(await alice.locator('select[data-model]').inputValue(), model);
        fail = false;
        await alice.locator('button[data-user]').click();
        await status.filter({ hasText: 'Saved for shylock/agent-earn-money' }).waitFor();
        assert.equal(saved.alice.model, model);
        assert.equal(saved.alice.agent, 'pi-rpc');
        assert.equal(await alice.getAttribute('data-dirty'), 'false');
        assert.equal(await bob.locator('select[data-effort]').inputValue(), 'high');
        assert.equal(await bob.getAttribute('data-dirty'), 'true');
        assert.equal(loads, 1, 'saving must not reload and discard another user\'s edits');
        assert.equal(await wouldWarn(), true, 'another row still has unsaved edits');
        await bob.locator('select[data-effort]').selectOption('');
        await page.waitForFunction(() => !document.querySelector('tr[data-dirty="true"]'));
        assert.equal(await wouldWarn(), false, 'reverting edits clears the warning');
        await page.reload();
        assert.equal(await alice.locator('select[data-model]').inputValue(), model);
        assert.deepEqual(errors, []);
    } finally {
        await browser.close();
    }
});

for (const editResetRow of [false, true]) {
    test(`reset stays committed after dismissing unload (reset row edited: ${editResetRow})`, async () => {
        const browser = await chromium.launch({ headless: true });
        try {
            const page = await browser.newPage();
            const errors = [];
            page.on('pageerror', error => errors.push(error.message));
            let resets = 0;
            let loads = 0;
            let overridden = true;
            await page.route('**/admin/agent-models', route => route.fulfill({ json: { supported: true, models: [] } }));
            await page.route('**/admin/agent-settings', route => {
                const body = route.request().postDataJSON();
                assert.equal(body.user, 'alice');
                assert.equal(body.repository, 'owner/project');
                assert.equal(body.reset, true);
                resets++;
                overridden = false;
                return route.fulfill({ status: 204 });
            });
            await page.route(/\/admin\?/, route => {
                loads++;
                const rows = ['alice', 'bob'].map(user => fs.readFileSync('web/admin-user-row.html', 'utf8')
                    .replaceAll('{user}', user)
                    .replace('{agent_options}', '<option value="pi-rpc" data-effort-levels="low medium high xhigh">pi-rpc</option>')
                    .replace('{model_options}', `<option value="">Agent default</option><option value="old-model"${user === 'alice' && overridden ? ' selected' : ''}>old-model</option><option data-custom-model>Custom model…</option>`)
                    .replace('{effort_disabled}', '').replace('{effort_options}', '<option value="">Agent default</option><option value="high">high</option>')).join('');
                const html = fs.readFileSync('web/admin.html', 'utf8')
                    .replace('{user_rows}', rows).replaceAll('{repository}', 'owner/project')
                    .replace('{rows}', '').replace('{thread_rows}', '').replace('{capacity}', '')
                    .replaceAll('{{', '{').replaceAll('}}', '}');
                return route.fulfill({ contentType: 'text/html', body: html });
            });
            await page.goto('http://admin.test/admin?repository=owner/project');
            const row = user => page.locator('tr').filter({ has: page.locator(`button[data-user="${user}"]`) });
            const alice = row('alice');
            const bob = row('bob');
            if (editResetRow) await alice.locator('select[data-effort]').selectOption('high');
            await bob.locator('select[data-effort]').selectOption('high');
            const stayed = new Promise(resolve => page.once('dialog', async dialog => {
                assert.equal(dialog.type(), 'beforeunload');
                await dialog.dismiss();
                resolve();
            }));
            await alice.locator('button[data-reset-user]').click();
            await stayed;
            assert.equal(resets, 1);
            assert.equal(overridden, false);
            assert.equal(loads, 1, 'Stay cancels reload');
            assert.match(await alice.locator('[data-save-status]').textContent(), /Reset saved.*Bot defaults are active/);
            assert.equal(await alice.getAttribute('data-dirty'), 'false');
            assert.equal(await alice.locator('select[data-model]').inputValue(), '');
            assert.equal(await alice.locator('button[data-user]').isDisabled(), true, 'removed override cannot be saved back');
            assert.equal(await alice.locator('select[data-model]').isDisabled(), true);
            assert.equal(await bob.locator('select[data-effort]').inputValue(), 'high');
            assert.equal(await bob.getAttribute('data-dirty'), 'true');
            assert.equal(await bob.locator('select[data-effort]').isEnabled(), true);
            // After clearing the other edit, reload restores live, effective defaults.
            await bob.locator('select[data-effort]').selectOption('');
            await page.reload();
            assert.equal(await alice.locator('select[data-model]').inputValue(), '');
            assert.equal(await alice.locator('button[data-user]').isEnabled(), true);
            assert.deepEqual(errors, []);
        } finally {
            await browser.close();
        }
    });
}

test('clear repo-wide settings confirms the active scope and preserves edits on failure', async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        const row = fs.readFileSync('web/admin-user-row.html', 'utf8')
            .replaceAll('{user}', 'alice')
            .replace('{agent_options}', '<option value="one" data-effort-levels="high">One</option>')
            .replace('{model_options}', '<option value="">Agent default</option>')
            .replace('{effort_disabled}', '').replace('{effort_options}', '<option value="">Default</option><option>high</option>');
        const html = fs.readFileSync('web/admin.html', 'utf8')
            .replace('{user_rows}', row).replace('{rows}', '').replace('{thread_rows}', '')
            .replace('{capacity}', '').replaceAll('{{', '{').replaceAll('}}', '}');
        await page.route('**/admin/agent-models', route => route.fulfill({ json: { supported: true, models: [] } }));
        await page.route(/\/admin(\?|$)/, route => {
            const repo = new URL(route.request().url()).searchParams.get('repository') || '';
            return route.fulfill({ contentType: 'text/html', body: html.replaceAll('{repository}', repo) });
        });
        const requests = [];
        await page.route('**/admin/clear-repository-settings', route => {
            requests.push(route.request().postDataJSON());
            return route.fulfill({ status: requests.length === 1 ? 500 : 204 });
        });
        const clear = page.locator('#clear-repository');
        await page.goto('http://admin.test/admin');
        assert.equal(await clear.isHidden(), true);
        await page.goto('http://admin.test/admin?repository=owner/project');
        await page.locator('input[name=repository]').fill('other/repo');
        const effort = page.locator('select[data-effort]');
        await effort.selectOption('high');
        page.once('dialog', dialog => {
            assert.match(dialog.message(), /owner\/project/);
            return dialog.dismiss();
        });
        await clear.click();
        assert.deepEqual(requests, []);
        page.on('dialog', dialog => {
            assert.equal(dialog.type(), 'confirm');
            return dialog.accept();
        });
        await clear.click();
        await page.getByText('Clear failed (500)').waitFor();
        assert.equal(await effort.inputValue(), 'high');
        await Promise.all([page.waitForEvent('load'), clear.click()]);
        assert.deepEqual(requests, [{ repository: 'owner/project' }, { repository: 'owner/project' }]);
        assert.equal(await effort.inputValue(), '');
    } finally {
        await browser.close();
    }
});
