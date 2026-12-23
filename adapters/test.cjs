const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn, execFileSync } = require('node:child_process');
const readline = require('node:readline');
const { once } = require('node:events');
const target = path.resolve(__dirname, '../target');
const assembly = path.resolve(process.env.CODEWAYMARK_ROSLYN || path.join(target, 'roslyn/v4/Release/net10.0/CodeWaymark.Roslyn.dll'));

for (const language of ['cs', 'ts', 'js']) {
  test(language + ' tracks typed call consumers and literal constants by symbol', () => {
    const cs = language === 'cs', ts = language === 'ts';
    const api = 'rules.' + language, client = 'run.' + language;
    const rules = (cs ? [
      'class Rules {',
      ' public const int Limit = 42;',
      ' public const bool Ready = true;',
      ' public const string Label = "PRIVATE_LITERAL";',
      ' public const int Folded = 41 + 1; public static int Mutable = 42;',
      ' public static int Decide(int n) => n;',
      ' public static bool Check(int n) => n == 1;',
      ' public static string Text() => Label;',
      ' public enum Mode { Idle } public const Mode Default = 0;',
      '}'
    ] : [
      'export const Other = 0;',
      'export const Limit = 42;',
      'export const Ready = true;',
      'export const Label = "PRIVATE_LITERAL";',
      'export const Folded = 41 + 1; export let Mutable = 42;',
      'export function Decide(n) { return 1; }',
      'export function Check(n) { return n === 1; }',
      'export function Text()' + (ts ? ': "PRIVATE_LITERAL"' : '') + ' { return Label; }'
    ]).join('\r\n');
    const limit = cs ? 'Rules.Limit' : 'Cutoff';
    const variable = cs ? 'var' : 'let';
    const run = [
      cs ? 'class Client { void Run() {' : 'import * as Rules from "./rules"; import {Limit as Cutoff} from "./rules"; function Run() {',
      `/* Привет 🦀 */ ${variable} x = Rules.Decide(${limit}); ${variable} y = Rules.Decide(0);`,
      'Rules.Check(x);',
      'switch (x) { case 1: break; }',
      'y++; if (y == 0) {}',
      'if (Rules.Check(1)) {}',
      `${variable} ok = Rules.Check(0);`,
      'if (!ok) {}',
      `${variable} z = Rules.Decide(0);`,
      'if (Rules.Check(z)) {}',
      'if (Rules.Ready) Rules.Text();',
      `${variable} label = Rules.Label;`,
      `${variable} sum = Rules.Mutable + Rules.Folded;`,
      'Missing(0);',
      cs ? 'var labelName = nameof(Rules.Label); var mode = Rules.Default; var idle = Rules.Mode.Idle;' :
        'const ratio = 2.5; const rounded = 9007199254740993; let n = ratio + rounded;',
      cs ? '} }' : '}'
    ].join('\r\n');
    const files = [api, client];
    const input = [rules, rules.replace('42', '-12')].map(source =>
      JSON.stringify({files, changed: files, sources: {[api]:source, [client]:run}}) + '\n').join('');
    const output = execFileSync(cs ? 'dotnet' : process.execPath,
      [cs ? assembly : path.join(__dirname, 'typescript.cjs')], { input, encoding:'utf8' });
    assert.doesNotMatch(output, /PRIVATE_LITERAL/);
    const [first, edited] = output.trim().split('\n').map(row => JSON.parse(row));
    const facts = first.facts[client];
    const calls = facts.filter(f => f.kind.endsWith('call') && f.name !== 'nameof');
    assert.deepEqual(calls.map(f => f.name_span && run.slice(...f.name_span)),
      ['Decide', 'Decide', 'Check', 'Check', 'Check', 'Decide', 'Check', 'Text', 'Missing']);
    const integer = cs ? 'int' : 'number', boolean = cs ? 'bool' : 'boolean';
    assert.deepEqual(calls.map(f => f.value_type),
      [integer, integer, boolean, boolean, boolean, integer, boolean, 'string', undefined]);
    assert.deepEqual(calls.filter(f => f.consumer_line || f.consumer_kind)
      .map(f => [f.result, f.line, f.consumer_kind, f.consumer_line]), [
      ['x', 2, 'switch', 4], [undefined, 6, 'if', 6], ['ok', 7, 'if', 8], [undefined, 10, 'if', 10]
    ]);
    assert.equal(calls[2].bindings[0].source_line, 2);
    const constants = batch => batch.facts[client].filter(f => f.constant !== undefined);
    assert.deepEqual(constants(first).map(f =>
      [f.kind, run.slice(...f.span), f.target_file, f.target_line, f.value_type, f.constant]), [
      ['read', cs ? 'Limit' : 'Cutoff', api, 2, integer, '42'],
      ['read', 'Ready', api, 3, boolean, 'true'],
      ['read', 'Label', api, 4, 'string', '<string>']
    ]);
    assert.equal(constants(edited)[0].constant, '-12');
    assert.equal(first.typed_version, 6);
  });

  test(language + ' resolves a cross-file call, edits and deletion', { timeout: 45000 }, async t => {
    fs.mkdirSync(target, { recursive: true });
    const cwd = fs.mkdtempSync(path.join(target, 'проверка-'));
    const cs = language === 'cs';
    const child = spawn(cs ? 'dotnet' : process.execPath, [
      cs ? assembly : path.join(__dirname, 'typescript.cjs')
    ], { cwd, stdio: ['pipe', 'pipe', 'inherit'] });
    const closed = once(child, 'close');
    t.after(async () => {
      child.stdin.end();
      await closed;
      fs.rmSync(cwd, { recursive: true });
    });
    const rows = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    let hasCR = false;
    if (cs) child.stdout.on('data', chunk => { hasCR ||= chunk.includes(13); });
    const api = 'src/store.' + language;
    const client = 'src/cart.' + language;
    const files = [api, client];
    let symbols, links, shapes, layouts, imports;
    const request = async (changed, edited, file = client, sources) => {
      child.stdin.write(JSON.stringify({ files, changed, edited, sources }) + '\n');
      const { value, done } = await rows.next();
      assert.equal(done, false, 'expected NDJSON response');
      assert.doesNotMatch(value, /PRIVATE_LITERAL/);
      let facts, typed_version;
      ({ facts, symbols, links, shapes, layouts, imports, typed_version } = JSON.parse(value));
      assert.equal(typed_version, 6);
      for (const part of [facts, symbols, links])
        assert.deepEqual(Object.keys(part).sort(), [...changed].sort());
      if (cs) {
        assert.deepEqual(Object.keys(layouts || {}).sort(), [...changed].sort());
        for (const file of changed) assert.match(layouts[file], /^[0-9a-f]{64}$/);
      }
      return facts[file];
    };
    fs.mkdirSync(path.join(cwd, 'src'));
    const store = cs ?
      'class Store {\n public static int Price(int amount, string label) => amount;\n public static void Put(string tag, int quantity, int backup, params int[] other) {}\n}' :
      'export class Store {\n static Price(amount, label) { return amount; }\n static Put(tag, quantity, backup, ...other) {}\n}';
    const caller = cs ?
      'using System;\nclass Cart { int state; public event Action Changed;\n int Run(int amount) {\n' :
      'import { Store } from "./store";\nclass Cart { state = 0;\n Run(amount) {\n';
    const source = caller + (cs ? 'var' : 'const') + ' total = Store.Price(\namount, "PRIVATE_LITERAL");\n'
      + 'if (this.state > amount) throw ' + (cs ? 'new Exception(); Changed?.Invoke();' : 'new Error(); this.emit("PRIVATE_LITERAL");')
      + '\nthis.state = total;\n'
      + (cs ? 'System.IO.File.WriteAllText("PRIVATE_LITERAL", "PRIVATE_LITERAL");'
            : 'localStorage.setItem("PRIVATE_LITERAL", total);')
      + (cs ? '\nStore.Put(backup: this.state, tag: "PRIVATE_LITERAL", quantity: total);'
            : '\nStore.Put("PRIVATE_LITERAL", total, this.state);')
      + '\nStore.Put("PRIVATE_LITERAL", 1, amount + 1, total);'
      + (cs ? '' : '\nStore.Put(...values, total);')
      + '\nreturn total;\n}\n'
      + (cs ? 'int Repeat(int n) { n++; var' : 'Repeat(n) { n++; let')
      + ' x = Store.Price(n, "PRIVATE_LITERAL");\nx = 0; return Store.Price(x, "PRIVATE_LITERAL"); }\n'
      + (cs ? '' : 'Shadow(n) { [0].map(n => Store.Price(n, "PRIVATE_LITERAL"));\n'
        + 'var y = Store.Price(0, "PRIVATE_LITERAL"); var y = 1; return Store.Price(y, "PRIVATE_LITERAL"); }\n')
      + '}\n';
    const write = (file, text) => fs.writeFileSync(path.join(cwd, file), text);
    // Rust holds snapshot A, while the filesystem temporarily contains B.
    const temporary = store.replace('Price(', 'Temporary(');
    write(api, temporary);
    write(client, source);
    const first = await request(files, [], client, { [api]: store, [client]: source });
    write(api, store);
    assert.ok(first.some(f => f.name === 'Store.Price' && f.target_file === api));
    const second = await request([client], [api], client, { [api]: temporary });
    assert.ok(!second.some(f => f.name === 'Store.Price' && f.target_file === api));
    write(api, temporary);
    const restored = await request([client], [api], client, { [api]: store });
    write(api, store);
    assert.deepEqual(restored, first);
    const calls = cs
      ? 'namespace A { partial class C { static int Id(int x)=>x; static string Id(string x)=>x; } }\r\n'
        + 'namespace A { partial class C { void Run(int a, int b) { Id(a); Id(b); Id("PRIVATE_LITERAL"); Console.WriteLine(a); Missing(a); } } }'
      : (language === 'ts' ? 'function Id(x:number):number; function Id(x:string):string; ' : '')
        + 'function Id(x){return x;}\r\nfunction Run(a' + (language === 'ts' ? ':number, b:number' : ', b')
        + ') { Id(a); Id(b); Id("PRIVATE_LITERAL"); Math.abs(a); Missing(a); }';
    const positioned = '\uFEFF// 🦀\r\n' + calls.replace('Id(a)', '/* 🦀 */ Id(a)');
    const inspect = async text => (await request([client], [client], client, { [client]: text }))
      .filter(f => f.owner === 'Run' && f.kind.endsWith('call'));
    const sites = await inspect(positioned);
    assert.deepEqual(sites.map(f => f.span && positioned.slice(...f.span)),
      ['Id(a)', 'Id(b)', 'Id("PRIVATE_LITERAL")', cs ? 'Console.WriteLine(a)' : 'Math.abs(a)', 'Missing(a)']);
    const [a, b, literal, external, unknown] = sites;
    assert.ok(a.symbol_id && a.symbol_id === b.symbol_id);
    if (language !== 'js') {
      assert.notEqual(a.symbol_id, literal.symbol_id);
      assert.deepEqual([a.value_type, literal.value_type], [cs ? 'int' : 'number', 'string']);
    }
    assert.ok(external.symbol_id && external.kind === 'call' && !external.target_file);
    assert.ok(!unknown.symbol_id && unknown.kind === 'unknown_call');
    for (const site of [a, b, literal]) {
      const decls = symbols[client].filter(s => s.symbol_id === site.symbol_id);
      assert.equal(decls.length, 1);
      assert.equal(decls[0].line, site.target_line);
    }
    const moved = await inspect(positioned.replace('Id(a)', '   Id(a)'));
    assert.equal(moved[0].span[0], a.span[0] + 3);
    assert.equal(moved[0].symbol_id, a.symbol_id);
    write(client, positioned);
    assert.deepEqual((await request([client])).filter(f => f.owner === 'Run' && f.kind.endsWith('call')), sites);
    const duplicate = cs
      ? 'namespace A; file class C { int Id(int x)=>x; int Run(int x)=>Id(x); }'
      : 'export function Id(x){return x;} export function Run(x){return Id(x);}';
    const localId = (await request(files, files, client, { [api]: duplicate, [client]: duplicate }))
      .find(f => f.kind === 'call');
    assert.ok(localId.symbol_id && symbols[client].some(s => s.symbol_id === localId.symbol_id));
    assert.ok(!symbols[api].some(s => s.symbol_id === localId.symbol_id));
    const scoped = cs
      ? 'class C { void Run(){ { int Id(int x)=>x; Id(1); } { int Id(int x)=>x; Id(2); } } }'
      : 'function Run(){ { const Id=x=>x; Id(1); } { const Id=x=>x; Id(2); } }';
    const locals = (await inspect(scoped)).map(f => f.symbol_id);
    assert.ok(locals[0] && locals[1] && locals[0] !== locals[1]);
    assert.deepEqual((await inspect('\r\n' + scoped)).map(f => f.symbol_id), locals);
    const incomplete = await inspect(positioned.replace('Id(a)', 'Id(a'));
    assert.ok(incomplete[0] && !incomplete[0].span && !incomplete[0].name_span);
    if (cs) {
      const partial = await request(files, files, client, {
        [api]: 'partial class C { public partial int Save(int value); }',
        [client]: 'partial class C { public partial int Save(int n)=>n; int Go(int x)=>Save(value:x); }'
      });
      const save = partial.find(f => f.kind === 'call');
      assert.equal(save.target_file, client);
      assert.deepEqual(save.argument_parameters, ['n']);
      assert.equal(save.bindings[0].parameter, 'n');
    } else if (language === 'ts') {
      const overloads = 'function pick(x:string):string; function pick(x:number):number;\n'
        + 'function pick(value:any){return value;}\nfunction Run(a:string){return pick(a);}';
      const [pick] = await inspect(overloads);
      const [signature, , body] = symbols[client].filter(s => s.name === 'pick');
      assert.equal(pick.symbol_id, signature.symbol_id);
      assert.equal(pick.target_line, 1);
      assert.deepEqual(pick.argument_parameters, ['x']);
      assert.deepEqual(pick.bindings, [{input:'a',parameter:'x',forwarded:true}]);
      assert.equal(pick.implementation_id, body.symbol_id);
      const [ambiguous] = await inspect(overloads + '\nfunction pick(value:any){return value;}');
      assert.equal(ambiguous.implementation_id, undefined);
      const invalid = await inspect(positioned.replace('Id(b)', 'Id(true)'));
      assert.ok(invalid[1].kind === 'unknown_call' && !invalid[1].symbol_id);
      const union = await inspect('class A { f(x:string){return x;} } class B { f(x:string){return x;} }'
        + 'function Run(u:A|B, x:string) { u.f(x); if (u instanceof A) u.f(x); }');
      assert.equal(union[0].kind, 'unknown_call');
      assert.ok(!union[0].target_file && !union[0].symbol_id && !union[0].bindings);
      assert.ok(union[1].name === 'A.f' && union[1].symbol_id);
    }
    write(client, source);
    await request(files);
    const asynchronous = cs
      ? 'class Similar { public int Result => 1; public void Wait() {} }\n'
        + 'class Worker { Task<int> Job() => Task.FromResult(1); ValueTask<int> Next() => default;\n'
        + ' void Run(Similar x, Task<int> t){ /* 🦀 */ Job(); Next(); t.Wait(); var n=t.Result; x.Wait(); n=x.Result; } }'
      : (language === 'ts' ? 'declare function Job():Promise<number>;\n' : 'function Job(){return Promise.resolve(1)}\n')
        + 'function lookalike(){return {then:1}}\n'
        + 'function Run(){ /* 🦀 */ Job(); Promise.resolve(3); lookalike(); unknown(); }';
    const typed = (await request([client], [client], client, { [client]: asynchronous }))
      .filter(f => f.owner === 'Run' && f.typed);
    const expected = cs ? [['Job()', 'task'], ['Next()', 'value_task'], ['t.Wait()', 'blocking_wait'], ['t.Result', 'blocking_result']]
      : [['Job()', 'promise'], ['Promise.resolve(3)', 'promise']];
    assert.deepEqual(typed.map(f => f.typed), expected.map(([text,kind]) =>
      ({end:asynchronous.lastIndexOf(text)+text.length,kind})));
    assert.ok(typed.every(f => !f.target_file || f.target_file === client));
    await request([client], [client], client, { [client]: source });
    child.stdin.write(JSON.stringify({ files, changed: [client], edited: [api], sources: {} }) + '\n');
    assert.equal(JSON.parse((await rows.next()).value).error, 'missing_source');
    write(api, store);
    write(client, source);
    const facts = await request(files, []);
    if (cs) {
      const event = facts.find(f => f.kind === 'unknown_call' && f.name === 'Invoke');
      assert.equal(source.slice(...event.span), 'Changed?.Invoke()');
    }
    assert.deepEqual(symbols[api].find(s => s.name === 'Store::Price'), {
      name: 'Store::Price', kind: 'method', line: 2, end: 2, signature: '(amount, label)',
      symbol_id: first.find(f => f.name === 'Store.Price').symbol_id
    });
    assert.ok(symbols[client].some(s => s.name === 'Cart::state' && s.kind === 'field' && s.line === 2));
    assert.ok(symbols[client].some(s => s.name === 'Cart::Run' && s.line === 3 && s.end === (cs ? 12 : 13)));
    const call = facts.find(f => f.kind === 'call' && f.name === 'Store.Price');
    assert.ok(call && call.owner === 'Run' && call.line === 4 && call.arguments === 'amount' &&
      call.result === 'total' && call.target_file === api && call.target_line === 2, JSON.stringify(facts));
    assert.deepEqual(call.bindings, [{ input: 'amount', parameter: 'amount', forwarded: true }]);
    assert.equal(facts.find(f => f.kind === 'return' && f.detail === 'total').bindings[0].source_line, 4);
    const [put, ...skipped] = facts.filter(f => f.name === 'Store.Put');
    assert.deepEqual(put.argument_parameters, cs ? ['backup', 'tag', 'quantity'] : ['tag', 'quantity', 'backup']);
    assert.deepEqual(skipped[0].argument_parameters, ['tag', 'quantity', 'backup', '']);
    if (!cs) assert.deepEqual(skipped[1].argument_parameters, ['', '']);
    assert.deepEqual(put.bindings.sort((a, b) => a.parameter.localeCompare(b.parameter)), [
      { input: 'this.state', parameter: 'backup' },
      { input: 'total', parameter: 'quantity', source_line: 4 }
    ]);
    assert.equal(skipped.length, cs ? 1 : 2);
    assert.ok(skipped.every(f => !f.bindings));
    assert.deepEqual(facts.filter(f => f.owner === 'Repeat' && f.kind === 'call').map(f => f.bindings), [
      [{ input: 'n', parameter: 'amount' }], [{ input: 'x', parameter: 'amount' }]
    ]);
    if (!cs) assert.deepEqual(facts.filter(f => ['Shadow', '<anonymous>'].includes(f.owner) && f.bindings)
      .map(f => [f.owner, f.bindings]), [
      ['<anonymous>', [{ input: 'n', parameter: 'amount' }]], ['Shadow', [{ input: 'y', parameter: 'amount' }]]
    ]);
    for (const kind of ['read', 'guard', 'error', 'event', 'write', 'storage', 'return'])
      assert.ok(facts.some(f => f.kind === kind && f.owner === 'Run'), kind);
    const local = cs ? 'var' : 'let';
    const price = x => 'Store.Price(' + x + ', "PRIVATE_LITERAL");\n';
    write(client, caller
      + local + ' copy = amount;\n' + local + ' scaled = copy * 2;\n' + price('scaled')
      + local + ' sum = amount + copy;\n' + price('sum')
      + local + ' conditional = amount > 1 ? amount : 1;\n' + price('conditional')
      + local + ' mutable = amount; mutable++;\n' + price('mutable')
      + local + ' alias = mutable;\n' + price('alias')
      + local + ' adjusted = this.state - 1;\n' + price('adjusted')
      + local + ' producer = ' + price('scaled') + price('producer')
      + 'try { throw new ' + (cs ? 'InvalidOperationException' : 'TypeError') + '("PRIVATE_LITERAL"); }'
      + (cs ? ' catch (InvalidOperationException ex) { }' : ' catch (ex) { }')
      + '\nif (scaled > 1) return scaled;\nreturn this.state;\n}\n}\n');
    const transforms = await request([client]);
    const [scaled, sum, conditional, mutable, aliasCopy, adjusted, , producer] =
      transforms.filter(f => f.name === 'Store.Price').map(f => f.bindings[0]);
    assert.deepEqual(scaled.derivations, [
      { input: 'amount', output: 'copy', operation: 'copy', line: 4, forwarded: true },
      { input: 'copy', output: 'scaled', operation: '*', line: 5 }
    ]);
    assert.deepEqual(adjusted.derivations, [{ input: 'this.state', output: 'adjusted', operation: '-', line: 15 }]);
    for (const skipped of [sum, conditional, mutable, aliasCopy, producer]) assert.ok(!skipped.derivations);
    assert.equal(producer.source_line, 17);
    assert.equal(transforms.find(f => f.name === 'throw').detail, cs ? 'InvalidOperationException' : 'TypeError');
    assert.equal(transforms.find(f => f.name === 'catch').detail, cs ? 'InvalidOperationException' : undefined);
    assert.equal(transforms.find(f => f.kind === 'return' && f.name === 'this.state').detail, 'this.state');
    assert.deepEqual(transforms.find(f => f.kind === 'return' && f.name === 'scaled').bindings,
      [{ ...scaled, parameter: 'return' }]);
    const cast = cs ? '(int)amount' : language === 'ts' ? 'amount as number' : 'amount';
    write(client, caller
      + local + ' converted = ' + cast + ';\n' + price('converted')
      + local + ' suffix = "PRIVATE_LITERAL" + amount;\nStore.Price(0, suffix);\n'
      + Array.from({ length: 7 }, (_, i) => local + ' d' + i + ' = ' + (i ? 'd' + (i - 1) : 'amount') + ';\n').join('')
      + price('d6')
      + (cs ? '' : 'if (amount) { var maybe = amount; }\n' + price('maybe')
        + '{ const amount = 4; const shadow = amount; ' + price('shadow') + '}\n')
      + 'return Store.Price(amount, "PRIVATE_LITERAL").value;\n}\n'
      + (cs ? 'async Task<int> Resolve(Task<int> pending)' : 'async Resolve(pending)')
      + ' { ' + local + ' resolved = await pending; return resolved; }\n}\n');
    const boundaries = await request([client]);
    const [converted, suffix, chain, ...other] =
      boundaries.filter(f => f.name === 'Store.Price' && f.bindings).map(f => f.bindings[0]);
    assert.equal(converted.derivations[0].operation, language === 'js' ? 'copy' : 'cast');
    assert.equal(suffix.derivations[0].operation, '+');
    assert.equal(chain.derivations.length, 6);
    assert.ok(other.every(b => !b.derivations), JSON.stringify(other));
    assert.equal(boundaries.find(f => f.kind === 'return' && f.owner === 'Run').detail, undefined);
    assert.equal(boundaries.find(f => f.kind === 'return' && f.owner === 'Resolve')
      .bindings[0].derivations[0].operation, 'await');
    write(client, caller
      + (cs ? 'Func<int> job = () => {' : 'runJob(() => {')
      + 'if (amount > 0) throw new ' + (cs ? 'InvalidOperationException' : 'RangeError') + '();\n'
      + 'return this.state;' + (cs ? '};' : '});')
      + (cs ? 'int Named() { return this.state; }' : 'const Named = () => { return this.state; };')
      + '\nreturn amount;\n}\n}\n');
    const callbacks = await request([client]);
    assert.deepEqual(callbacks.filter(f => f.kind === 'error' || f.kind === 'return')
      .map(f => [f.owner, f.detail]), [
      ['<anonymous>', cs ? 'InvalidOperationException' : 'RangeError'], ['<anonymous>', 'this.state'],
      ['Named', 'this.state'], ['Run', 'amount']
    ]);
    if (cs) {
      const closure = callbacks.find(f => f.kind === 'error').closure;
      assert.equal(closure?.length, 2);
      assert.deepEqual(callbacks.find(f => f.kind === 'return' && f.owner === '<anonymous>').closure, closure);
      assert.equal(callbacks.find(f => f.owner === 'Named').closure, undefined);
    }
    assert.deepEqual(callbacks.find(f => f.kind === 'return' && f.owner === 'Run').bindings,
      [{ input: 'amount', parameter: 'return', forwarded: true }]);
    write(client, caller + 'amount++; return amount;\n}\n}\n');
    assert.ok(!(await request([client])).find(f => f.kind === 'return' && f.owner === 'Run').bindings);
    write(client, caller + local + ' gross = amount * 2;\nthis.state = gross;\n'
      + 'Send("PRIVATE_LITERAL", gross);\nthis.state += amount;\nreturn amount;\n}\n}\n');
    const destinations = await request([client]);
    const writes = destinations.filter(f => f.kind === 'write' && f.name.endsWith('.state'));
    const sent = destinations.find(f => f.name === 'Send');
    assert.deepEqual(writes[0].bindings[0].derivations, [
      { input: 'amount', output: 'gross', line: 4, operation: '*', forwarded: true }
    ]);
    assert.equal(writes[1].bindings, undefined);
    assert.deepEqual(sent.sinks, [{ ...writes[0].bindings[0], parameter: '#2' }]);
    write(client, source);
    await request([client]);
    write(api, '\n' + store);
    write(client, source.replaceAll('Price', 'Missing'));
    const shifted = await request([client], [api]);
    assert.ok(shifted.some(f => f.name === 'Store.Price' && f.target_line === 3));
    assert.ok(symbols[client].some(s => s.name === 'Cart::Run'));
    const edited = await request([client]);
    assert.ok(edited.some(f => f.kind === 'unknown_call' && f.name.endsWith('Missing') && !f.bindings));
    assert.ok(!edited.some(f => f.name.endsWith('Price')));
    if (!cs) {
      const type = language === 'ts' ? ':number' : '';
      write(api, `export const price = (net${type}) => net;`);
      write(client, `import {price as fee} from "./store"; function launch(n${type}){const total=fee(n);return total;}`);
      const alias = (await request(files)).find(f => f.kind === 'call' && f.owner === 'launch');
      assert.equal(fs.readFileSync(path.join(cwd, client), 'utf8').slice(...alias.name_span), 'fee');
      assert.ok(symbols[api].some(s => s.name === 'price' && s.kind === 'function' && s.signature === '(net)'));
      assert.ok(links[client].some(l => l.kind === 'imports' && l.name === 'price' && l.target_file === api));
      assert.equal(alias.name, 'price');
      assert.equal(alias.target_file, api);
      assert.equal(alias.result, 'total');
      assert.deepEqual(alias.bindings, [{ input: 'n', parameter: 'net', forwarded: true }]);
      const view = 'src/view.' + language + 'x';
      files.push(view);
      const jsx = 'import {price} from "./store";\nexport function View(n) {\n'
        + '  return <div title="price(n)">price(n){/* price(n) */}\n'
        + '    <span>{price(n)}</span></div>;\n}';
      const template = async source => (await request([view], [view], view, { [view]: source }))
        .filter(f => f.kind.endsWith('call')).map(f => [f.owner, f.name, f.line, f.target_file, f.target_line]);
      assert.deepEqual(await template(jsx), [['View', 'price', 4, api, 1]]);
      assert.deepEqual(await template('\n' + jsx), [['View', 'price', 5, api, 1]]);
      files.pop();
      const barrel = 'src/barrel.' + language;
      const bridge = 'src/bridge/index.' + language;
      files.push(barrel, bridge);
      const chain = {
        [client]: 'import {fee} from "./bridge"; import "./bridge"; function launch(n){return fee(n);}',
        [bridge]: 'export {price as fee} from "../barrel.js";',
        [barrel]: 'export * from "./store"; export * from "external";'
      };
      const calls = await request(files, Object.keys(chain), client, chain);
      assert.deepEqual(imports, { [client]: [bridge], [bridge]: [barrel], [barrel]: [api], [api]: [] });
      assert.ok(calls.some(f => f.kind === 'call' && f.target_file === api));
      const detached = await request([barrel, bridge, client], [barrel], client, { [barrel]: 'export {};' });
      assert.deepEqual(imports, { [client]: [bridge], [bridge]: [barrel], [barrel]: [] });
      assert.ok(!detached.some(f => f.target_file === api));
      files.splice(2);
    }
    write(client, source);
    files.shift();
    fs.unlinkSync(path.join(cwd, api));
    const removed = await request([client]);
    assert.ok(removed.some(f => f.kind === 'unknown_call' && f.name.endsWith('Price')));
    assert.ok(!removed.some(f => f.target_file === api));
    assert.ok(!links[client].some(l => l.target_file === api));

    files.unshift(api);
    const js = language === 'js';
    const prefix = cs ? 'Shop.Core::' : '';
    write(api, cs
      ? 'namespace Shop.Core;\npublic class Base {}\npublic interface IStore {\n int Save(int id);\n}'
      : 'export class Base {}\n' + (js ? '' : 'export interface IStore {\n Save(id:number): number;\n}'));
    write(client, cs
      ? 'namespace Shop.Core;\nclass Db : Base, IStore {\n public int Save(int id) => id;\n public void Run(IStore store, string tag="PRIVATE_LITERAL") {\n store.Save(1);\n new Base();\n }\n}'
      : 'import {Base as Parent' + (js ? '' : ', IStore') + '} from "./store";\nclass Db extends Parent'
        + (js ? '' : ' implements IStore') + ' {\n Save(id) { return id; }\n Run(store' + (js ? '' : ':IStore')
        + ', tag="PRIVATE_LITERAL") {\n store.Save(1);\n new Parent();\n }\n}');
    const implementation = await request(files);
    const db = prefix + 'Db';
    assert.ok(symbols[client].some(s => s.name === db + '::Run' && s.signature === '(store, tag)' && s.end === 7));
    const edge = (kind, owner, name, line, target_line) =>
      assert.ok(links[client].some(l => l.kind === kind && l.owner === owner && l.name === prefix + name &&
        l.target_file === api && l.target_line === target_line && l.line === line), JSON.stringify(links[client]));
    edge('extends', db, 'Base', 2, cs ? 2 : 1);
    edge('instantiates', db + '::Run', 'Base', 6, cs ? 2 : 1);
    if (!js) {
      edge('implements', db, 'IStore', 2, cs ? 3 : 2);
      if (cs) edge('implements', db + '::Save', 'IStore::Save', 3, 4);
      assert.ok(symbols[api].some(s => s.kind === 'interface' && s.name === prefix + 'IStore'));
      assert.ok(symbols[api].some(s => s.kind === 'method' && s.name === prefix + 'IStore::Save'));
      assert.ok(implementation.some(f => f.kind === 'call' && f.name === 'IStore.Save' && f.line === 5 &&
        f.target_file === api && f.target_line === (cs ? 4 : 3)));
    }
    if (cs) {
      await request([client], [client], client, { [client]: 'interface Default { int F(int n) => 0; } class Child : Default { public string F(string n) => n; }' });
      assert.ok(!links[client].some(l => l.kind === 'implements' && l.owner === 'Child::F'));
      const operations = 'using Disk = System.IO.File;\nclass File { public static void ReadAllText(string path) {} }\n'
        + 'class Касса { void Add(int x) {} void Запись(List<int> товары, string path) {\n'
        + 'File.ReadAllText(path); Disk.ReadAllText(path); Add(1); товары.Contains(1); товары.Add(1); } }';
      const writes = (await request([client], [client], client, { [client]: operations }))
        .filter(f => f.kind === 'storage' || f.kind === 'write');
      assert.deepEqual(writes.map(f => [f.owner, f.kind, f.name]), [
        ['Запись', 'storage', 'File.ReadAllText'], ['Запись', 'write', 'товары.Add']
      ]);
      assert.equal(hasCR, false, 'Roslyn NDJSON uses a single LF between replies, including errors');
      const shape = async (type, arg, expr) => {
        const code = `class Item { int Cost(${type} ${arg}) { return Price(${expr}); } int Price(int n) => n; }`;
        await request([client], [client], client, { [client]: code });
        assert.match(shapes[client], /^[0-9a-f]{64}$/);
        return shapes[client];
      };
      const original = await shape('int', 'id', 'id');
      const positions = layouts[client];
      assert.equal(await shape('int', 'id', 'id + 1'), original);
      assert.equal(layouts[client], positions);
      assert.notEqual(await shape('long', 'id', 'id'), original);
      assert.notEqual(await shape('int', 'other', 'id'), original);
      assert.equal(layouts[client], positions);
      const tuple = 'class Result { public static (bool Ok, string Message\n) Read(string text="PRIVATE_LITERAL") => (true, text); }';
      await request([client], [client], client, { [client]: tuple });
      const previous = { shape: shapes[client], layout: layouts[client], symbols: symbols[client] };
      await request([client], [client], client, { [client]: tuple.replace(' Message\n', '\nMessage') });
      assert.equal(shapes[client], previous.shape);
      assert.deepEqual(symbols[client], previous.symbols);
      assert.notEqual(layouts[client], previous.layout);
      await request([client]);
      const imports = '_Imports.razor';
      const page = 'src/Cart.razor';
      files.push(imports, page);
      write(imports, '@using Shop.Core\n@using Parent = Shop.Core.Base\n');
      write(page, '@inject Db Store\n@code {\n Base Item => new Base();\n IStore Service => Store;\n}\n'
        + '<button>Store.Save(2)</button>\n@functions\n{\n'
        + ' void Checkout(int id) { var brace = "}"; Service.Save(id); }\n}\n'
        + '@*\n@code { void Skip() { Store.Save(1); } }\n*@\n');
      const inspect = async sources => {
        const calls = await request([page, imports], [imports], page, sources);
        assert.ok(symbols[page].every(s => s.line >= 1 && s.line <= s.end && s.end <= 13));
        assert.ok(!links[page].some(l => l.kind === 'imports'));
        assert.ok(symbols[page].some(s => s.name === 'Cart::Service' && s.line === 4));
        assert.ok(symbols[page].some(s => s.name === 'Cart::Checkout' && s.line === 9 && s.end === 9));
        assert.ok(!symbols[page].some(s => s.name.endsWith('Skip')));
        return calls.filter(f => f.kind === 'call' && f.target_file);
      };
      assert.deepEqual((await inspect()).map(f => [f.owner, f.line, f.name, f.target_file, f.target_line]),
        [['Checkout', 9, 'IStore.Save', api, 4]]);
      assert.ok(links[page].some(l => l.kind === 'instantiates' &&
        l.target_file === api && l.owner === 'Cart::Item' && l.line === 3));
      write(imports, '@using Missing;\n');
      assert.deepEqual(await inspect(), []);
      assert.ok(!links[page].some(l => l.name === 'Shop.Core::Base'));
      write(page, '@code { void Temporary() {} }');
      assert.ok((await inspect({ [imports]: '@using Shop.Core' })).some(f => f.name === 'IStore.Save'));
      const captured = '@inject Db Store\n@code { void Snapshot() { Store.Save(1); } }';
      assert.ok((await request([page], [page], page, { [page]: captured }))
        .some(f => f.owner === 'Snapshot' && f.name === 'Db.Save'));
      write(page, '@using Shop.Core\n@inject Db Store\n@code { void Checkout() { Store.Save(1); } }');
      assert.ok((await request([page], [page], page)).some(f => f.name === 'Db.Save' && f.line === 3 &&
        f.target_file === client && f.target_line === 3));
      assert.ok(symbols[page].some(s => s.name === 'Cart::Checkout' && s.line === 3));
      write(page, '@namespace Ui\n@using Shop.Core\n@inject Db Store\n@code { void Checkout() { Store.Save(1); } }\n');
      await request([page]);
      assert.ok(symbols[page].some(s => s.name === 'Ui::Cart::Checkout' && s.line === 4));
      assert.ok(symbols[page].every(s => s.end <= 4));

      const catalog = 'namespace Shop.Core;\nclass Catalog {\n public int Status { get; }\n'
        + ' public int Price(int id) => id;\n public Task<int> Load(int id) => Task.FromResult(id);\n}';
      const razor = [
        '@inject Catalog Store',
        '<p>Store.Price(9) @@Store.Price(9) @* @Store.Price(9) *@</p>',
        '@{',
        '    var label = "} @Store.Price(9)"; // } Store.Price(9)',
        '    var total = Store.Price(item.Status);',
        '    var pending = Store.Load(item.Status);',
        '}',
        '@if (Store.Status > 0) {',
        '  <span title="@(Store.Price(total))">@Store.Status @Store.Price(item.Status)</span>',
        '}',
        '@code { Catalog item => Store; }'
      ].join('\r\n');
      const rendered = await request([page], [imports, api, page], page,
        { [imports]: '@using Shop.Core', [api]: catalog, [page]: razor });
      assert.deepEqual(rendered.filter(f => f.kind.endsWith('call'))
        .map(f => [f.name, f.line, f.target_file, f.target_line, f.result]), [
          ['Catalog.Price', 5, api, 4, 'total'], ['Catalog.Load', 6, api, 5, 'pending'],
          ['Catalog.Price', 9, api, 4, undefined], ['Catalog.Price', 9, api, 4, undefined]
        ]);
      assert.deepEqual(rendered.filter(f => f.name === 'Catalog.Status' && f.kind === 'read')
        .map(f => [f.line, f.target_line]), [[5, 3], [6, 3], [8, 3], [9, 3], [9, 3]]);
      assert.equal(rendered.find(f => f.name === 'Catalog.Load').typed.end,
        razor.indexOf('Store.Load(item.Status)') + 'Store.Load(item.Status)'.length);
      assert.ok(rendered.some(f => f.line === 9 && f.bindings?.[0]?.source_line === 5));
      const moved = await request([page], [page], page, { [page]: '\n' + razor });
      assert.ok(moved.some(f => f.name === 'Catalog.Load' && f.line === 7));
      const behind = page + '.cs';
      const other = 'elsewhere/Cart.RAZOR.cs';
      const markup = '@inject Catalog Store\n@{ var total = Store.Price(item.Status); }';
      const member = 'namespace Ui;\npublic partial class Cart { Shop.Core.Catalog item; }';
      const priceCalls = async sources => (await request([page], Object.keys(sources), page, sources))
        .filter(f => f.kind === 'call' && f.target_file)
        .map(f => [f.owner, f.line, f.name, f.target_file, f.target_line, f.result]);
      const price = [['BuildRenderTree', 2, 'Catalog.Price', api, 4, 'total']];
      files.push(other);
      assert.deepEqual(await priceCalls({ [page]: markup, [other]: member.replace('Ui;', 'Other;') }), []);
      files.push(behind);
      assert.deepEqual(await priceCalls({ [behind]: member }), price);
      assert.deepEqual(await priceCalls({ [other]: member }), []);
      assert.deepEqual(await priceCalls({
        [behind]: member.replace('item;', 'another;'), [other]: member.replace('partial ', '')
      }), []);
      assert.deepEqual(await priceCalls({ [other]: member.replace('Ui;', '@Ui;') }), []);
      assert.deepEqual(await priceCalls({ [behind]: member }), []);
      assert.deepEqual(await priceCalls({ [other]: member.replace('Ui;', 'Other;') }), price);
      assert.deepEqual(await priceCalls({ [behind]: member.replace('partial ', '') }), []);
      assert.deepEqual(await priceCalls({ [behind]: member }), price);
      assert.deepEqual(await priceCalls({ [page]: '@namespace Elsewhere\n' + markup }), []);
      assert.deepEqual(await priceCalls({
        [page]: '@namespace Demo.Pages\n' + markup,
        [behind]: member.replace('Ui;', 'Demo.\n Pages;')
      }), [['BuildRenderTree', 3, 'Catalog.Price', api, 4, 'total']]);
      assert.deepEqual(await priceCalls({
        [imports]: '@using Shop.Core\n@namespace Demo', [page]: markup,
        [behind]: member.replace('Ui;', 'Demo.src;')
      }), price);
      assert.deepEqual(await priceCalls({ [imports]: '@using Shop.Core\n@namespace Other' }), []);
      const nested = 'sales-west/Panel.razor';
      files.push(nested, nested + '.cs');
      const panel = await request([nested], [nested, nested + '.cs'], nested, {
        [nested]: markup, [nested + '.cs']: member.replace('Ui;', 'Other;').replace('Cart', 'Panel')
      });
      assert.ok(!panel.some(f => f.name === 'Catalog.Price' && f.target_file));
      files.splice(-2);
      assert.deepEqual(await priceCalls({ [imports]: '@using Shop.Core', [behind]: member }), price);
      files.pop();
      assert.deepEqual(await priceCalls({}), []);
      files.pop();
      const split = '@inject Catalog Store\n'
        + '@code { void Skip() { @* Store.Price(9); *@ } }\n'
        + '@if (Store.Status > 0) { <b>🥇 @(Store @* hide *@ .Load(1))</b> }\n';
      const fragments = await request([page], [page], page, { [page]: split });
      assert.deepEqual(fragments.filter(f => f.kind.endsWith('call'))
        .map(f => [f.owner, f.name, f.line, f.typed?.end]), [
          ['BuildRenderTree', 'Catalog.Load', 3, split.indexOf('Load(1)') + 'Load(1)'.length]
        ]);
      assert.ok(symbols[page].every(s => s.end <= 3));
      const shadowing = [
        '@{ var id = 1; }',
        '@code {',
        ' string id = "unrelated";',
        ' int Go(int n) => 1;',
        ' int Go(string n) => 2;',
        '}',
        '@Go(id)'
      ].join('\n');
      const scoped = await request([page], [page], page, { [page]: shadowing });
      assert.deepEqual(scoped.filter(f => f.kind === 'call' || f.kind === 'read')
        .map(f => [f.name, f.line, f.target_line]), [['Cart.Go', 7, 4]]);
      assert.equal(symbols[page].filter(s => s.name === 'Cart::BuildRenderTree').length, 1);
      assert.deepEqual(symbols[page].filter(s => s.name === 'Cart::Go').map(s => s.line), [4, 5]);
      const unchanged = { shape: shapes[page], layout: layouts[page] };
      const shifted = await request([page], [page], page, { [page]: '\n' + shadowing });
      assert.equal(shapes[page], unchanged.shape);
      assert.notEqual(layouts[page], unchanged.layout);
      assert.ok(shifted.some(f => f.name === 'Cart.Go' && f.line === 8 && f.target_line === 5));
      const withWeb = '@inject Catalog Store\n<p>🥇 @Store.Load(1)</p>\n@code { HttpContext? Request => null; }';
      const webRazor = await request([page], [page], page, { [page]: withWeb });
      assert.equal(webRazor.find(f => f.name === 'Catalog.Load').typed.end,
        withWeb.indexOf('Store.Load(1)') + 'Store.Load(1)'.length);
      const repeated = '@Run()\n@code { Task Run() => Task.CompletedTask; HttpContext? Request => null; }\n@Run()';
      const projection = '\uFEFF@namespace Shop\r\n<p>🙂 @Run(1)</p>\r\n<p>@(Run(@* note *@2))</p>\r\n'
        + '@code { int Run(int x) => x; }';
      const mapped = (await request([page], [page], page, { [page]: projection }))
        .filter(f => f.name === 'Cart.Run');
      assert.equal(mapped.length, 2);
      assert.equal(projection.slice(...mapped[0].span), 'Run(1)');
      assert.equal(projection.slice(...mapped[0].name_span), 'Run');
      assert.equal(mapped[1].span, undefined);
      assert.equal(mapped[1].name_span, undefined);
      assert.ok(symbols[page].some(s => s.name === 'Shop::Cart::Run' && s.symbol_id === mapped[0].symbol_id));
      const twice = await request([page], [page], page, { [page]: repeated });
      assert.deepEqual(twice.filter(f => f.name === 'Cart.Run').map(f => f.span),
        [[1, 6], [repeated.length - 5, repeated.length]]);
      assert.deepEqual(twice.filter(f => f.name === 'Cart.Run').map(f => [f.line, f.target_line, f.typed.end]),
        [[1, 2, 6], [3, 2, repeated.length]]);
      const event = repeated + '\n<button @onclick="@(() => Run())">Go</button>';
      const action = await request([page], [page], page, { [page]: event });
      const click = action.find(f => f.name === 'Cart.Run' && f.line === 4);
      assert.deepEqual(click?.closure, [4, 21]);
      assert.equal(click.typed.end, event.lastIndexOf('Run()') + 'Run()'.length);
      // Changing implicit imports to explicit ones can reuse the same C# tree, but not its source offsets.
      const implicit = 'class Demo { HttpContext? Request => null; Task Wait() => Task.Delay(1); }';
      const explicit = 'using Microsoft.AspNetCore.Builder;using Microsoft.AspNetCore.Http;'
        + 'using Microsoft.Extensions.DependencyInjection;' + implicit;
      for (const code of [implicit, explicit]) {
        const calls = await request([client], [client], client, { [client]: code });
        assert.equal(calls.find(f => f.name === 'Task.Delay').typed.end,
          code.indexOf('Task.Delay(1)') + 'Task.Delay(1)'.length);
      }
      assert.ok(!(await request([page], [imports], page, { [imports]: '@using Missing' }))
        .some(f => f.target_file === api));

      const factory = [
        'record Box(string data);',
        'class Factory {',
        ' Box Make(string value) { return new Box(value); }',
        ' Box Wrap(string value) => new(value);',
        ' Box Changed(string value) { value = "PRIVATE_LITERAL"; return new Box(value); }',
        ' Box Literal() => new Box("PRIVATE_LITERAL");',
        ' Box Missing(string value) => new Unknown(value);',
        '}'
      ].join('\n');
      const built = await request([client], [client], client, { [client]: factory });
      assert.deepEqual(built.filter(f => f.kind === 'return' && f.bindings), [
        { owner: 'Make', line: 3 }, { owner: 'Wrap', line: 4 }
      ].map(({ owner, line }) => ({
        owner, line, kind: 'return', name: 'Box', detail: 'Box',
        bindings: [{ input: 'Box', parameter: 'return', derivations: [
          { input: 'value', output: 'Box', operation: 'new', line, forwarded: true }
        ] }]
      })));

      const runtimes = execFileSync('dotnet', ['--list-runtimes'], { encoding: 'utf8' });
      if (/^Microsoft\.AspNetCore\.App 10\./m.test(runtimes)) {
        const plain = 'src/Plain.cs';
        files.push(plain);
        const web = [
          '#nullable enable',
          'var app = WebApplication.CreateBuilder(args).Build();',
          'var store = app.Services.GetRequiredService<Stock>();',
          'store.Write();',
          'app.MapGet("/", (HttpContext http) => {',
          '  var service = http.RequestServices.GetService<Stock>();',
          '  return service.Read();',
          '});'
        ].join('\n');
        const input = {
          [client]: web,
          [api]: 'class Stock {\n public void Write() {}\n public int Read() => 1;\n}',
          [plain]: 'class Plain { void Test(IServiceProvider sp) { sp.GetRequiredService<Stock>().Write(); } }'
        };
        const resolved = await request([client, api], [client, api, plain], client, input);
        assert.deepEqual(resolved.filter(f => f.target_file === api && f.kind === 'call')
          .map(f => [f.name, f.line, f.target_line]), [['Stock.Write', 4, 2], ['Stock.Read', 7, 3]]);
        assert.ok(!(await request([plain], [], plain, {})).some(f => f.name === 'Stock.Write'));
      } else t.diagnostic('ASP.NET Core 10 not installed, skipped web references');
    }
  });
}
