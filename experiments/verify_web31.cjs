// Run with Node and a local Playwright installation against an isolated fixture.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const {basename, join, resolve} = require('node:path');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {createInterface} = require('node:readline');
const {chromium} = require(process.env.CODEWAYMARK_PLAYWRIGHT || 'playwright');

async function run(binary) {
    const root = fs.mkdtempSync(join(os.tmpdir(), 'codewaymark-web31-'));
    fs.writeFileSync(join(root, 'rules.py'), [
        'def check(n):',
        '    if n is None: raise ValueError("private")',
        '    if n < 0: return False',
        '    compute(n)', ''
    ].join('\n'));
    const server = spawn(resolve(binary), ['--web', root], {windowsHide:true, stdio:['ignore','pipe','inherit']});
    const stopped = once(server, 'exit');
    let browser;
    try {
        const lines = createInterface({input:server.stdout});
        const [url] = await once(lines, 'line', {signal:AbortSignal.timeout(20000)});
        assert.equal(new URL(url).hostname, '127.0.0.1');
        browser = await chromium.launch({channel:process.env.CHROME_CHANNEL || 'chrome', headless:true});
        const page = await browser.newPage({viewport:{width:1440,height:960}});
        page.setDefaultTimeout(15000);
        const errors = [];
        page.on('pageerror', e => errors.push(e.message));
        await page.goto(url);
        await page.waitForFunction(() => document.title.endsWith(' · CodeWaymark'));
        assert.equal(await page.title(), basename(root) + ' · CodeWaymark');
        assert.equal(await page.locator('header .brand').innerText(), 'CodeWaymark');
        await page.click('[data-tool="build_flow"]');
        const version = page.locator('#request [name="behavior_version"]');
        const outcomes = page.locator('#request [name="include_outcomes"]');
        assert.equal(await version.isDisabled(), true);
        await outcomes.check();
        assert.equal(await version.inputValue(), '1');
        await page.fill('#request [name="file"]','rules.py');
        await page.fill('#request [name="symbol"]','check');
        async function query(expected) {
            const response = page.waitForResponse(r => r.url().endsWith('/api/call') &&
                r.request().postDataJSON().name === 'build_flow');
            await page.click('#run');
            const reply = await response;
            assert.equal(reply.request().postDataJSON().arguments.behavior_version, expected);
            assert.equal(reply.status(), 200);
            return reply.json();
        }
        await version.selectOption('2');
        const newer = await query(2);
        assert.equal(newer.behavior_version, 2);
        assert.equal(newer.incomplete, true);
        await page.locator('#world text').filter({hasText:'check'}).first().waitFor();
        await page.click('[data-view="list"]');
        const card = page.locator('#list .record').filter({hasText:'выбросить ValueError'});
        await card.waitFor();
        const text = await card.textContent();
        for (const word of ['вернуть False','продолжение неизвестно','unsupported','стр. 2']) assert.ok(text.includes(word),text);
        assert.ok(!text.includes('private'));
        await page.click('#params');
        await version.selectOption('1');
        const old = await query(1);
        assert.ok(old.rows.some(r => r.kind === 'rule_gap'));
        assert.notEqual(newer.document, old.document);
        const saved = fs.readFileSync(join(root,newer.document),'utf8');
        assert.ok(saved.includes('выбросить `ValueError`') && !saved.includes('private'));
        await outcomes.uncheck();
        assert.equal(await version.isDisabled(), true);
        assert.deepEqual(errors,[]);
        console.log('Chrome passed: v2 graph, list, gaps, v1 fallback, Markdown and option state');
    } finally {
        if (browser) await browser.close();
        server.kill();
        await stopped;
        fs.rmSync(root,{recursive:true, force:true,maxRetries:3});
    }
}
run(process.argv[2]).catch(e => { console.error(e.message); process.exitCode = 1; });
