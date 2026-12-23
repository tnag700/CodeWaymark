const test = require('node:test');
const assert = require('node:assert/strict');
const {projectApi, importRepository} = require('./app.js');

const id = 'a4'.repeat(32);
const url = 'https://github.com/dtolnay/semver';
const report = {
    url, revision:'ab'.repeat(20), project_path:'snapshots/semver',
    tree_files:28, downloaded_files:28, indexed_files:17, parsed_files:15,
    skipped:{'Документация':11, 'Нет анализатора':2}, reused:false, snapshot_id:id
};

test('all snapshot reads and writes stay scoped, including index freshness checks and settings', async () => {
    const calls = [];
    const api = projectApi(new URLSearchParams('snapshot='+id), async (endpoint, options) => {
        calls.push([endpoint, options.headers['X-CodeWaymark-Snapshot']]);
        return Response.json({generation:'current'});
    });
    await api('info');
    await api('call', {name:'get_context',arguments:{file:'src/lib.rs'}});
    await api('settings', {depth:2});
    assert.deepEqual(calls, [['./api/info',id], ['./api/call',id], ['./api/settings',id]]);
});

test('ambiguous and malformed snapshot links cannot silently open the original project or send paths', async () => {
    for (const value of ['','../folder','a'.repeat(63), id+'&snapshot='+id]) {
        const api = projectApi(new URLSearchParams('snapshot='+value), () => assert.fail('unexpected request'));
        await assert.rejects(api('info'), /снимка/);
    }
});

test('import is explicit and submits only the public URL and optional revision', async () => {
    const calls = [];
    const api = projectApi(new URLSearchParams('project_path=/tmp/foo'), async (endpoint, options) => {
        calls.push([endpoint, options.method, options.headers, JSON.parse(options.body)]);
        return Response.json(report);
    });
    assert.deepEqual(calls, []);
    const result = await importRepository(api, ' '+url+' ', ' ');
    await importRepository(api, url, ' release/v1 ');
    const headers = {'Content-Type':'application/json'};
    assert.deepEqual(calls, [
        ['./api/call','POST',headers,{name:'import_repository',arguments:{url}}],
        ['./api/call','POST',headers,{name:'import_repository',arguments:{url,revision:'release/v1'}}]
    ]);
    assert.deepEqual(result, {...report, href:'./?snapshot='+id});
});

test('public GitLab subgroups and Bitbucket repositories are accepted without credentials', async () => {
    for (const address of ['https://gitlab.com/group/team/repo.git','https://bitbucket.org/team/repo']) {
        const result = await importRepository(async (_,call) => ({...report, ...call.arguments}), address, '');
        assert.equal(result.url, address);
    }
    for (const address of ['ssh://github.com/u/r','http://github.com/u/r','https://github.com.example/u/r',
        'https://token@github.com/u/r', url+'?token=abc', url+'#main', 'https://github.com/user']) {
        await assert.rejects(importRepository(() => assert.fail('unexpected request'), address,''), /HTTPS/);
    }
});

test('abort interrupts the pending import and retry uses a fresh signal', async () => {
    const controller = new AbortController();
    const api = projectApi(new URLSearchParams(), async (_, {signal}) => {
        if (signal !== controller.signal) return Response.json({...report,reused:true});
        return new Promise((_,reject) => signal.addEventListener('abort', () => reject(signal.reason)));
    });
    const pending = importRepository(api,url,'main',controller.signal);
    controller.abort();
    await assert.rejects(pending, {name:'AbortError'});
    const retry = await importRepository(api,url,'main',new AbortController().signal);
    assert.equal(retry.reused,true);
});

test('failed imports report server errors and invalid snapshot IDs never become links', async () => {
    const api = projectApi(new URLSearchParams(), async () =>
        Response.json({error:'Недостаточно места'}, {status:400}));
    await assert.rejects(importRepository(api,url,''), /Недостаточно места/);
    await assert.rejects(importRepository(async () => ({...report,snapshot_id:'../folder'}),url,''), /снимка/);
});
