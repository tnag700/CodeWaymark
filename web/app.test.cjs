const test = require('node:test');
const assert = require('node:assert/strict');
const {graph, layout, argumentsFor, neighboursFor, description, indexedPage, nodeTitle} = require('./app.js');

test('behavior v2 uses numeric arguments and attaches decision evidence to its own declaration',()=>{
    const version = {name:'behavior_version',type:'select-one',value:'2'};
    assert.deepEqual(argumentsFor([version]),{behavior_version:2});
    assert.deepEqual(argumentsFor([{...version,disabled:true}]),{});
    const row={file:'a.py',line:9,kind:'decision',label:'check → n < 0 → вернуть False · продолжение неизвестно',
        data:{schema:2,from:'check',declaration:9,gaps:['unsupported'],branches:[{condition:'n < 0',line:10,action:{line:11}}],tail:{kind:'unknown'}}};
    const model=graph([{file:'a.py',line:2,kind:'entry',data:{from:'check',declaration:2}},row]);
    assert.equal(model.nodes.length,2);
    assert.equal(model.nodes.find(n=>n.rows.includes(row)).declaration,9);
    assert.match(description(row),/n < 0.*10.*11/);
    assert.match(description(row),/unsupported/);
});

test('discovered paths preserve local terminals and effect locations',()=>{
    const row={kind:'scenario',provenance:'inferred',file:'shop.py',line:1,label:'buy → charge',
        data:{from:'buy',declaration:1,entry_kind:'http',entry_line:8,steps:[],
            effect:{file:'shop.py',line:4,symbol:'buy',declaration:1,kind:'state',operation:'update'}}};
    const local=graph([row]);
    assert.equal(local.links.length,1);
    assert.equal(local.links[0].from.declaration,1);
    assert.match(description(row),/shop.py:4/);
    assert.match(description(row),/shop.py:8/);
    row.data.steps.push({kind:'call',file:'shop.py',line:2,from:'buy',declaration:1,
        to:{file:'api.py',line:7,symbol:'charge'},to_declaration:7,provenance:'indexed'});
    row.data.effect={file:'api.py',line:12,symbol:'charge',declaration:7,kind:'return'};
    const path=graph([row]);
    assert.equal(path.nodes.length,3);
    assert.equal(path.links[1].from,path.links[0].to);
    assert.equal(path.links[1].to.file,'api.py');
    assert.match(description(row),/api.py:12/);
});

test('async calls on one line keep separate operation sites without inventing target declarations',()=>{
    const {nodeCaption}=require('./app.js');
    const {contextTarget}=require('./context.js');
    const rows=[5,20,35].map(column=>({kind:'async',file:'io.py',line:9,provenance:'inferred',
        data:{from:'slow',declaration:7,to:'time.sleep',relation:'blocking',column,approximate:true}}));
    const model=graph(rows);
    assert.equal(model.links.length,3);
    assert.deepEqual(model.links.map(e=>nodeCaption(e.to)),['io.py:9:5','io.py:9:20','io.py:9:35']);
    for (const edge of model.links) {
        assert.equal(edge.to.name,'time.sleep');
        assert.equal(edge.from,model.links[0].from);
        assert.deepEqual(contextTarget(edge.to),{file:'io.py'});
        assert.match(description(edge.rows[0]),/blocking/);
        assert.match(description(edge.rows[0]),/примерн|приблизит/i);
    }
    layout(model,'vertical');
    const labels=model.links.map(e=>e.badge[0]).sort((a,b)=>a-b);
    assert.ok(labels.slice(1).every((x,i)=>x-labels[i]>=72),labels.join(','));
});

test('async navigation follows the resolved overload and keeps the call site for each occurrence',()=>{
    const {contextTarget}=require('./context.js');
    const rows=[5,20].map(column=>({kind:'async',file:'Loop.cs',line:17,provenance:'Roslyn',
        to:{file:'Job.cs',line:12},data:{from:'Loop::Run',declaration:3,to:'Job::Start',relation:'await',column,approximate:true}}));
    const overload={...rows[0],line:18,to:{file:'Job.cs',line:25}};
    const model=graph([...rows,overload]);
    const [first,other]=model.links;
    assert.equal(model.links.length,2);
    assert.deepEqual(contextTarget(first.from),{file:'Loop.cs',symbol:'Loop::Run',line:3});
    assert.deepEqual(contextTarget(first.to),{file:'Job.cs',symbol:'Job::Start',line:12});
    assert.equal(neighboursFor(other.to,{},'incoming').line,25);
    assert.match(description(rows[0]),/await/);
    const expanded=graph([...rows,overload],false,new Map([[first.to.key,{rows:[]}]]));
    assert.deepEqual(expanded.links[0].rows,rows);
});

test('approximate async relations remain visible even between the same two methods',()=>{
    const rows=['call','await'].map((relation,i)=>({kind:'async',file:'a.py',line:7+i,provenance:'Tree-sitter',
        to:{file:'a.py',line:1},data:{from:'run',declaration:6,to:'read',relation,column:5,approximate:true}}));
    const model=graph(rows);
    const {links}=model;
    assert.deepEqual(links.map(e=>e.relation),['call','await']);
    assert.ok(links.every(e=>e.inferred));
    const calls={kind:'calls',file:'a.py',line:7,to:{file:'a.py',line:1},
        data:{caller:'run',caller_line:6,callee_symbol:'read'}};
    const expanded=graph(rows,false,new Map([[links[0].from.key,{rows:[calls]}]]));
    assert.equal(expanded.links.length,3);
    for (const mode of ['layers','vertical','radial']) {
        for (const view of [model,expanded]) {
            layout(view,mode);
            const [a,b]=view.links.map(e=>e.badge);
            assert.ok(Math.abs(a[0]-b[0])>=50 || Math.abs(a[1]-b[1])>=20,mode);
        }
    }
});

test('expose evidence and publication state without presenting runtime claims',()=>{
    const {readinessText}=require('./app.js');
    const text=description({kind:'map',data:{operations:[
        {operation:'Open',status:'found',owner:'Start',line:15},
        {operation:'Send',status:'ambiguous'},{operation:'Ack',status:'missing'}]}});
    assert.match(text,/Open.*15.*Start/);
    assert.match(text,/Send.*неоднозначно/);
    assert.match(text,/Ack.*не найдено/);
    assert.match(readinessText('publishing'),/обновляется/);
    assert.match(readinessText('unverified'),/ревизия/i);
});

test('external diagnostics and scenario priorities are visible',()=>{
    const sarif={kind:'diagnostic',file:'a.py',line:3,data:{tool:'lint',rule:'A1',level:'warning',verification:'sha256',message:'external'}};
    assert.match(description(sarif),/SHA-256/);
    assert.match(description(sarif),/external/);
    assert.match(description({...sarif,data:{...sarif.data,verification:'unverified'}}),/не подтвержден/i);
    assert.match(description({kind:'scenario',data:{entry_kind:'queue',priority:'high',steps:[],effect:{kind:'event'}}}),/высокий/i);
});

test('isolated paths choose a readable direction and label overloads by line', () => {
    const {pathLayout,nodeCaption}=require('./app.js');
    assert.equal(pathLayout(5,1000,680),'vertical');
    assert.equal(pathLayout(3,390,350),'vertical');
    assert.equal(pathLayout(3,1000,680),'layers');
    assert.equal(pathLayout(5,1500,480),'layers');
    const node={file:'Core/AtomicFile.cs',declaration:26};
    assert.equal(nodeCaption(node),'AtomicFile.cs:26');
    assert.equal(nodeCaption({...node,location:77}),'AtomicFile.cs:77');
});

test('directory titles preserve the original subsystem key for drill-down', () => {
    const models = graph(['docs/','./','src/components/'].map(label =>
        ({kind:'subsystem',label,file:'lib.rs',data:{files:1}}))).nodes;
    assert.deepEqual(models.map(nodeTitle),['docs','Корень проекта','components']);
    assert.deepEqual(models.map(n=>n.name),['docs/','./','src/components/']);
});

test('a change between the graph response and info leaves the page tied to its old generation', async () => {
    let generation = 'v1';
    const calls = [];
    async function api(endpoint, payload) {
        if (endpoint === 'info') return {generation};
        calls.push(payload);
        generation = 'v2';
        return {rows:['old']};
    }
    const query = {name:'trace_flow',arguments:{file:'app.ts',symbol:'start'}};
    const page = await indexedPage(api,query);
    assert.equal(page.generation,'v1');
    assert.equal(page.stale,true);
    assert.deepEqual(page.response.rows,['old']);
    const more = await indexedPage(api,{...query,arguments:{cursor:'old'}},'v1');
    assert.equal(more.stale,true);
    assert.deepEqual(calls,[query]);
});

test('cold start waits for the index before issuing a flow and never generates its scenario twice', async () => {
    const calls = [];
    let generation = null;
    async function api(endpoint,payload) {
        if (endpoint === 'info') return {generation};
        calls.push(payload.name);
        if (payload.name === 'get_architecture') generation = 'ready';
        return {rows:[payload.name]};
    }
    const page = await indexedPage(api,{name:'build_flow',arguments:{file:'a.rs',symbol:'run'}});
    assert.deepEqual(calls,['get_architecture','build_flow']);
    assert.equal(page.generation,'ready');
    assert.equal(page.stale,false);
    assert.deepEqual(page.response.rows,['build_flow']);
});

test('opening a neighbour keeps the base, merges duplicate sites and trims orphaned nested branches', () => {
    const call = (from,origin,to,target,line) => ({kind:'call',file:'a.rs',line,provenance:'indexed',
        to:{file:'a.rs',line:target}, data:{from,to,declaration:origin,to_declaration:target}});
    const base = [call('start',1,'run',5,3)];
    const [start,run] = graph(base).nodes;
    const branches = new Map([[run.key,{rows:[{...base[0],id:'other',depth:2},
        call('get',10,'run',5,12),call('run',5,'post',20,8),call('run',5,'post',30,9)]}]]);
    let g=graph(base,false,branches);
    assert.equal(g.nodes.length,5);
    assert.equal(g.links.length,4);
    assert.equal(g.links[0].count,1);
    const get=g.nodes.find(n=>n.symbol==='get');
    branches.set(get.key,{rows:[call('open',50,'get',10,55)]});
    assert.equal(graph(base,false,branches).links.length,5);
    branches.delete(run.key);
    assert.equal(graph(base,false,branches).links.length,1);
    branches.set(start.key,{rows:[call('get',10,'start',1,11)]});
    assert.equal(graph(base,false,branches).links.length,3);
    assert.equal(base.length,1);
    assert.deepEqual(neighboursFor(run,{include_inferred:true},'incoming'), {
        level:'symbol',path:'a.rs',symbol:'run',line:5,direction:'incoming',kind:'all',page_size:20,include_inferred:true
    });
});

test('a path expands precisely at an overload, and its return stays a reverse edge', () => {
    const step = {kind:'call',file:'a.py',line:9,from:'run',declaration:6,to_declaration:22,
        to:{file:'b.py',line:22,symbol:'cost'}};
    const route = {kind:'path', data:{steps:[step]}};
    const [,cost] = graph([route]).nodes;
    assert.equal(cost.declaration,22);
    const outcome = {kind:'return',file:'b.py',line:24,to:{file:'a.py',line:9},provenance:'inferred',
        data:{from:'cost',declaration:22,to:'run',to_declaration:6,returned:'fee',result:'total',terminal:true}};
    const g = graph([route],false,new Map([[cost.key,{rows:[outcome]}]]));
    assert.equal(g.nodes.length,2);
    assert.equal(g.links[1].to,g.links[0].from);
    assert.match(description(outcome),/fee → total/);
    assert.match(description({kind:'event',data:{handler:{symbol:'Write',file:'b.py',line:4},
        subscription:{file:'a.py',line:6}}}),/Write · b.py:4\nПодписка a.py:6/);
});

test('architectural returns go to the recipient declaration, not the call site', () => {
    const returning = {file:'b.go',line:7,kind:'return',to:{file:'a.go',line:24},
        data:{from:'price',to:'order',terminal:true,declaration:4,to_declaration:22,result:'sum'}};
    const error = {...returning,kind:'exception',data:{...returning.data,exception:'Failure'}};
    const g=graph([returning,error],true);
    assert.deepEqual(g.nodes.map(n=>[n.name,n.declaration]),[['price',4],['order',22]]);
    assert.equal(g.links[0].from.name,'price');
    assert.match(description(error), /Failure/);
    assert.match(description(returning), /sum/);
});

test('subsystem links join summaries and trace explanations remain separate from observation', () => {
    const sub = {kind:'subsystem',label:'Store',file:'db.rs',data:{files:3,basis:'linked by imports',internal_links:5}};
    const transfer = {kind:'call',file:'db.rs',to:{file:'server.rs'},data:{level:'subsystem',from:'Store',to:'API',count:2}};
    const g=graph([transfer,sub]);
    assert.equal(g.nodes.length,2);
    assert.equal(g.nodes[1].kind,'subsystem');
    assert.match(description(sub),/linked by imports/);
    const row={kind:'parent',provenance:'observed',data:{static_match:{level:'path',reason:'Цепочка вызовов',
        steps:[{kind:'call',file:'db.rs',line:1,to:{file:'app.rs',line:2},provenance:'indexed'}]}}};
    assert.match(description(row),/Цепочка вызовов/);
    assert.match(description(row),/db.rs:1 → app.rs:2/);
    assert.equal(row.provenance,'observed');
});

test('links keep counts, provenance, source evidence and disconnected modules', () => {
    const call = {kind:'call', file:'a/main.ts', to:{file:'b/lib.ts'}, data:{from:'a', to:'b', count:7}};
    const rows = [
        {kind:'module', file:'a/main.ts', label:'a', data:{files:3, languages:{typescript:3}}},
        {kind:'module', file:'c/probe.py', label:'c', data:{files:1}},
        call, {...call, kind:'dependency', data:{...call.data, count:5}},
        {...call, kind:'event', provenance:'inferred', data:{...call.data, count:1}}
    ];
    const result = graph(rows);
    assert.equal(result.nodes.length, 3);
    assert.equal(result.nodes.find(n => n.name === 'a').files, 3);
    assert.equal(result.links.length, 2);
    assert.equal(result.links[0].count, 12);
    assert.deepEqual(result.links[0].rows, rows.slice(2, 4));
    assert(result.links[1].inferred);
});

test('paths connect actual steps, preserving same-name symbols in distinct files and cycles', () => {
    const send = {from:'run', file:'a.js', line:7, kind:'http', provenance:'inferred',
        to:{file:'b.py', line:3, symbol:'run'}};
    const save = {from:'run', file:'b.py', line:6, kind:'call', to:{file:'b.py', symbol:'save'}};
    const result = graph([
        {kind:'path', data:{steps:[send]}}, {kind:'path', data:{steps:[send, save]}},
        {kind:'call', file:'b.py', to:{file:'a.js'}, data:{from:'save', to:'run'}},
        {kind:'state', file:'b.py', data:{owner:'save', state:'self.items', operation:'create'}}
    ]);
    assert.equal(result.nodes.length, 4);
    assert.equal(result.links.length, 4);
    assert.equal(result.links[0].count, 1);
    assert.equal(result.links[3].to.name, 'self.items');
    layout(result);
    assert.equal(new Set(result.nodes.map(n => [n.x,n.y].join())).size, 4);
});

test('project-only requests omit empty fields, preserve false and serialize numbers', () => {
    assert.deepEqual(argumentsFor([
        {name:'file',type:'text',value:' src/module.rs '},
        {name:'path',type:'text',value:''},
        {name:'line',type:'number',value:'123'},
        {name:'include_tests',type:'checkbox',checked:false},
        {name:'manifest',type:'text',value:'outside',disabled:true},
        {name:'project_path',type:'text',value:'..'}
    ]), {file:'src/module.rs', line:123, include_tests:false});
});

test('feature callers and callees keep direction and terminal effects retain their source', () => {
    const related_to = {file:'b.py', symbol:'load'};
    const {links} = graph([
        {kind:'ui', file:'a.py', data:{symbol:'render', reason:'caller', related_to}},
        {kind:'storage', file:'c.py', data:{symbol:'read', reason:'callee', related_to}},
        {kind:'return', file:'c.py', line:5, data:{from:'read', name:'value'}}
    ]);
    assert.deepEqual(links.map(l => [l.from.name, l.to.name]), [
        ['render','load'], ['load','read'], ['read','value']
    ]);
    assert.equal(links[2].rows[0].line, 5);
});

test('a documentation mention is not a callable symbol', () => {
    const docs = {kind:'docs', file:'guide.md', line:12, label:'Orders', data:{reason:'mention',symbol:'checkout'}};
    const {nodes} = graph([docs]);
    assert.equal(nodes[0].kind, 'docs');
    assert.equal(nodes[0].symbol, undefined);
});

test('compact scenarios keep operations on their methods and share resolved state', () => {
    const declaration = {file:'model.cs',line:9};
    const rows = [
        {kind:'call',file:'ui.cs',to:{file:'api.cs'},data:{from:'send',to:'save'}},
        {kind:'external',file:'ui.cs',line:5,data:{from:'send',name:'log'}},
        {kind:'state',file:'ui.cs',data:{from:'send',state:'Store.items',operation:'read',state_declaration:declaration}},
        {kind:'state',file:'api.cs',data:{from:'save',state:'Store.items',operation:'update',state_declaration:declaration}}
    ];
    const {nodes,links} = graph(rows,true);
    assert.equal(nodes.length,3);
    assert.equal(links.length,3);
    assert(nodes.find(n=>n.name==='send').rows.includes(rows[1]));
    assert.equal(nodes.find(n=>n.kind==='state').file,'model.cs');
    const local=rows.slice(2).map(row=>({...row,data:{...row.data,state:'self.items',state_declaration:null,declaration:1}}));
    assert.equal(graph(local,true).nodes.filter(n=>n.kind==='state').length,2);
});

test('a value trail connects a resolved callee to the precise caller in the following step', () => {
    const first = {kind:'argument',file:'ui.cs',line:9,to:{file:'model.cs',line:30},
        data:{caller:'App::Post',caller_line:2,callee:'Store.Save',callee_symbol:'Lib::Store::Save',parameter:'text',trail:[]}};
    const next = {kind:'argument',file:'model.cs',line:34,to:{file:'file.cs',line:13},
        data:{caller:'Lib::Store::Save',caller_line:30,callee:'Disk.Write',callee_symbol:'Disk::Write',parameter:'value',trail:['ui.cs:9:text']}};
    const {nodes,links} = graph([next,first]);
    assert.equal(nodes.length,3);
    assert.equal(links[0].from,links[1].to);
    assert.equal(links[0].from.symbol,'Lib::Store::Save');
    assert.equal(links[0].from.declaration,30);
    assert.deepEqual(links[0].from.rows,[next,first]);
    const other = {...first,line:10,to:{file:'model.cs',line:52}};
    const overloads = graph([first,other,next]);
    assert.notEqual(overloads.links[0].to,overloads.links[1].to);
    assert.equal(overloads.links[0].to,overloads.links[2].from);
    assert.equal(graph([first,{...next,file:'other.cs'}]).nodes.length,4);
    assert.equal(graph([first,{...next,data:{...next.data,caller:'Other::Store::Save'}}]).nodes.length,4);
    const unresolved = {...first,data:{...first.data,callee_symbol:undefined}};
    assert.equal(graph([unresolved,next]).nodes.length,4);
    const end = {kind:'return',file:'file.cs',line:19,data:{caller:'Disk::Write',caller_line:13}};
    assert.equal(graph([first,next,end]).nodes.length,4);
    assert.equal(graph([first,next,end],true).nodes.length,3);
});

test('returned values point from the producing callee back to the caller and its local output', () => {
    const call = {kind:'result',file:'ui.ts',line:15,to:{file:'model.ts',line:38},
        data:{caller:'render',caller_line:12,callee:'read',callee_symbol:'Store::read',result:'key'}};
    const local = {kind:'local',file:'ui.ts',line:17,data:{caller:'render',caller_line:12,input:'key',output:'message'}};
    const {links} = graph([call,local]);
    assert.deepEqual(links.map(e => [e.from.name,e.to.name]),[['Store::read','render'],['render','message']]);
    assert.equal(links[0].to,links[1].from);
});

function calls(...pairs) {
    return graph(pairs.map(([from,to]) => ({kind:'call',file:'lib.rs',to:{file:'lib.rs'},data:{from,to}})));
}

test('directed layout ranks merges after all predecessors and routes the bypass around the middle node', () => {
    const g = calls('ac','ab','bc');
    const [a,c,b] = g.nodes;
    layout(g);
    assert(a.x < b.x && b.x < c.x);
    assert(g.links[0].path.includes('L'));
    layout(g,'vertical');
    assert(a.y < b.y && b.y < c.y);
    layout(g,'radial');
    assert(Math.abs(a.x-(c.x+b.x)/2) < .01 && Math.abs(a.y-(c.y+b.y)/2) < .01);
});

test('neighbour ordering untangles crossed pairs in the same component', () => {
    const g = calls('ab','ac','ce','bd');
    g.nodes.reverse();
    const find = name => g.nodes.find(n => n.name === name);
    layout(g);
    assert.equal(Math.sign(find('b').y-find('c').y),Math.sign(find('d').y-find('e').y));
});

test('radial branches stay on the same side as their parent instead of cutting through the hub', () => {
    const g = calls('ab','ac','ad','be','bf');
    layout(g,'radial');
    const [a,b,,,e,f] = g.nodes;
    for (const n of [e,f]) assert((n.x-a.x)*(b.x-a.x)+(n.y-a.y)*(b.y-a.y) > 0);
});

test('all layouts separate nodes across cycles, disconnected groups and a wide fan-out', () => {
    const g = calls('ab','bc','ca','ba','bb','de',...Array.from('fghijklmnopqrstuvwxyz', t => 'd'+t));
    g.nodes.push({name:'alone'});
    for (const mode of ['layers','vertical','radial']) {
        const {width,height} = layout(g,mode);
        for (const [i,n] of g.nodes.entries()) {
            assert(n.x >= 0 && n.x+204 <= width+.01 && n.y >= 0 && n.y+68 <= height+.01);
            for (const m of g.nodes.slice(i+1)) {
                assert(Math.abs(n.x-m.x) >= 204 || Math.abs(n.y-m.y) >= 68);
            }
        }
        assert(g.links.every(e => /^M/.test(e.path) && !/NaN|undefined/.test(e.path)));
        const snapshot = g.nodes.map(n => [n.x,n.y]);
        layout(g,mode);
        assert.deepEqual(g.nodes.map(n => [n.x,n.y]),snapshot);
    }
});
