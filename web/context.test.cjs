const test = require('node:test');
const assert = require('node:assert/strict');
const {contextSpec, contextTips, contextTarget, coverageGroups, coverageNames, auditNotes, driftDetails} = require('./context.js');
const {graph} = require('./app.js');

test('a task cannot submit a stale symbol, structured response or pagination', () => {
    const task = contextSpec('task', true);
    assert.deepEqual(task.required, ['task']);
    assert.deepEqual(task.fields.sort(), ['budget_tokens', 'task', 'wait_for_index']);
});

test('each mode offers only compatible context parameters', () => {
    assert.deepEqual(contextSpec('symbol').required, ['symbol']);
    assert.deepEqual(contextSpec('file').required, ['file']);
    assert.deepEqual(contextSpec('method').required, ['symbol','file']);
    const trace = contextSpec('value', false);
    assert.deepEqual(trace.required, ['symbol','file','value','direction']);
    assert.ok(trace.fields.includes('depth') && trace.fields.includes('page_size'));
    for (const mode of ['file','symbol','method']) {
        const {fields} = contextSpec(mode);
        assert.ok(fields.includes('page_size') && fields.includes('focus'));
        assert.ok(!fields.includes('semantic') && !fields.includes('direction'));
        assert.ok(!contextSpec(mode, false).fields.includes('focus'));
    }
    assert.ok(contextSpec('method', false).fields.includes('semantic'));
});

const method = {file:'demo.py', symbol:'app::send', line:12};
const feature = {file:method.file, line:12, data:{symbol:method.symbol, reason:'symbol'}};
const docs = {kind:'docs', file:'README.md', line:3, data:{symbol:'send', reason:'mention'}};

test('suggestions distinguish overloads, exclude document hits and deduplicate files', () => {
    const rows = [docs, feature, {...feature,line:3}, {...feature,file:'other.py'}, feature];
    assert.deepEqual(contextTips(rows, 'file'), [{file:'demo.py'},{file:'other.py'}]);
    assert.deepEqual(contextTips(rows, 'symbol', 'demo.py'), [method,{...method,line:3}]);
    const definition = {kind:'method',file:method.file,label:method.symbol,line:12,depth:1};
    assert.deepEqual(contextTips([definition,{...definition,line:23},{...definition,kind:'property',line:9}], 'symbol'),
        [method,{...method,line:23}]);
});

test('details use the declaration line, never a call site or documentation line', () => {
    const decl = {file:method.file, line:12, kind:'function', label:method.symbol};
    assert.deepEqual(contextTarget({...decl,rows:[decl]}), method);
    assert.deepEqual(contextTarget({...feature,rows:[feature]}), method);
    assert.deepEqual(contextTarget({...docs,rows:[docs]}), {file:'README.md'});
    const call = {file:method.file,line:9,kind:'call',data:{from:method.symbol,to:'run'},to:{file:'run.js',line:2}};
    assert.deepEqual(contextTarget({file:method.file,symbol:method.symbol,rows:[call]}), {file:'demo.py',symbol:method.symbol});
    assert.deepEqual(contextTarget({file:'run.js',symbol:'run',rows:[call]}), {file:'run.js',symbol:'run',line:2});
    const data = {caller:method.symbol,caller_line:12,callee_symbol:'run'};
    const {nodes} = graph([{...call,data,kind:'argument'}]);
    assert.deepEqual(contextTarget(nodes[0]), method);
    assert.deepEqual(contextTarget(nodes[1]), {file:'run.js',symbol:'run',line:2});
    const field = graph([{...call,kind:'reads'}]).nodes[1];
    assert.deepEqual(contextTarget(field), {file:'run.js'});
    assert.deepEqual(contextTarget({file:'run.js',symbol:'<module>',declaration:1,rows:[]}), {file:'run.js'});
    const flow = graph([{...call,data:{...call.data,declaration:12}}]);
    assert.deepEqual(contextTarget(flow.nodes[0]), method);
    assert.deepEqual(contextTarget(flow.nodes[1]), {file:'run.js',symbol:'run',line:2});
});

test('coverage counts keep partial evidence separate from confirmed steps', () => {
    const rows = ['partial','matched','partial','none','shifted','unverified'].map(coverage => ({data:{coverage}}));
    const groups = coverageGroups(rows);
    assert.deepEqual(groups, {partial:2,matched:1,none:1,shifted:1,unverified:1});
    for (const key of Object.keys(groups)) assert.ok(coverageNames[key]);
});

test('HTTP endpoints without methods and event or queue sites never select a spurious overload', () => {
    const file = 'server.ts';
    for (const kind of ['http','queue','event']) {
        const terminal = kind === 'http', symbol = terminal ? 'HTTP GET @L42' : 'app::poll';
        const edge = {file:'client.ts',kind,line:9,to:{file,line:42},data:{from:'send',to:symbol,terminal}};
        const step = {...edge,from:'send',terminal,to:{...edge.to,symbol},data:undefined};
        for (const row of [edge, {kind:'path', data:{steps:[step]}}]) {
            const {nodes} = graph([row]);
            assert.deepEqual(contextTarget(nodes[0]), {file:'client.ts',symbol:'send'});
            assert.deepEqual(contextTarget(nodes[1]), terminal ? {file} : {file,symbol});
        }
    }
});

test('the audit shows total counts, revision and drift from the initial evidence', () => {
    assert.deepEqual(auditNotes(['project · git · 123abc','Покрытие · {"partial":7,"matched":3}']),
        ['Вся выборка · Подтверждено 3 · Частично 7','project · git · 123abc']);
    const drift = driftDetails({drift:'moved',baseline:{line:17,evidence:'participants'}});
    assert.match(drift, /Смещение строк/);
    assert.match(drift, /17 · participants/);
    assert.equal(driftDetails({}), '');
});
