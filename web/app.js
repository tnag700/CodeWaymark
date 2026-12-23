'use strict';

const effects = new Map([
    ['external','Внешний вызов'], ['unresolved','Неизвестный вызов'], ['storage','Хранилище'],
    ['write','Запись'], ['return','Возврат'], ['error','Ошибка'], ['limit','Предел глубины'],
    ['local','Значение'], ['sink','Приёмник']
]);

const asyncRelations = {await:'Ожидание', spawn:'Запуск задачи', join:'Группа задач',
    blocking:'Блокирующее ожидание', interval:'Периодический вызов', call:'Вызов'};
const terminals = {state:'Состояние',throw:'Исключение',return:'Возврат',event:'Событие',queue:'Очередь',
    http:'HTTP',websocket:'WebSocket',rpc:'RPC',blocking:'Блокировка',module:'Вызов из модуля'};
const operations = {create:'Создание',read:'Чтение',update:'Изменение',delete:'Удаление'};
const effectName = e => operations[e.operation] || terminals[e.kind] || e.kind;

// Preserve direction and provenance. Module summaries use module paths, while
// call sites require both the owning file and the symbol to identify a node.
function graph(rows, compact = false, branches = new Map()) {
    const nodes = new Map(), links = new Map(), steps = new Set();
    const work = branches.size ? rows.slice() : rows, sites = new Set();
    function node(key, name, file, kind, symbol) {
        if (!nodes.has(key)) {
            nodes.set(key, {key, name, file, kind, symbol, rows:[]});
            // Only follow branches still reachable from the original query.
            if (branches.has(key)) work.push(...branches.get(key).rows);
        }
        return nodes.get(key);
    }
    function method(file, name, declaration) {
        const key = JSON.stringify(['symbol', file, name, declaration]);
        const item = node(key, name || file, file, name ? 'symbol' : 'file', name);
        item.declaration = declaration;
        return item;
    }
    function link(from, to, row, count = 1) {
        const relation = row.kind === 'async' ? row.data.relation : undefined;
        const inferred = row.provenance === 'inferred' || row.data?.approximate === true;
        const id = JSON.stringify([from.key, to.key, inferred, relation]);
        if (branches.size && row.to) {
            const d = row.data || row;
            const site = JSON.stringify([id,row.kind,row.line,row.to.line,d.channel,d.result,d.exception,relation && d.column]);
            if (sites.has(site)) return;
            sites.add(site);
        }
        if (!links.has(id)) links.set(id, {id, from, to, rows:[], inferred, relation, count:0});
        const edge = links.get(id);
        edge.count += count;
        edge.rows.push(row);
        from.rows.push(row);
        if (to !== from) to.rows.push(row);
    }
    for (const row of work) {
        const {data:d = {}, file, to, kind, label} = row;
        const origin = d.caller_line ?? (Number.isInteger(d.declaration) ? d.declaration : undefined);
        if (d.steps) {
            for (const step of d.steps) {
                const id = JSON.stringify(step);
                if (steps.has(id)) continue;
                steps.add(id);
                link(method(step.file,step.from,step.declaration), method(step.to.file,step.to.symbol,step.to_declaration),
                    {...step, label:step.from + ' → ' + step.to.symbol});
            }
            if (d.effect) {
                const e = d.effect;
                const key = JSON.stringify(['effect',e.file,e.line,e.column,e.end_line,e.end_column,e.symbol,e.kind,e.operation]);
                const source = method(e.file,e.symbol,e.declaration);
                const end = node(key,effectName(e),e.file,'effect');
                end.location = e.line;
                link(source,end,row);
            }
        } else if (kind === 'async') {
            const caller = method(file,d.from,origin);
            if (to) link(caller,method(to.file,d.to,to.line),row);
            else {
                const key = JSON.stringify(['async',file,row.line,d.column,d.to,d.relation,origin]);
                const end = node(key,d.to,file,'async');
                end.location = row.line;
                end.column = d.column;
                link(caller,end,row);
            }
        } else if (d.files) {
            const item = node(label, label, file, kind);
            item.files = d.files;
            item.kind = kind;
            item.languages = Array.isArray(d.languages) ? d.languages : Object.keys(d.languages || {});
            item.rows.push(row);
        } else if (kind === 'span') {
            const item = node(d.span, d.static_symbol || label, file, kind);
            item.name = d.static_symbol || label;
            item.rows.push(row);
        } else if (d.from_span && to) {
            link(node(d.from_span, file, file, 'span'), node(d.to_span, to.file, to.file, 'span'), row);
        } else if (to && d.count) {
            const level = d.level || 'module';
            link(node(d.from,d.from,file,level), node(d.to,d.to,to.file,level), row, d.count);
        } else if (to) {
            // Only join value steps by a resolved declaration. A short name alone can be ambiguous.
            const caller = method(file,d.from || d.caller || d.owner,origin);
            const callee = method(to.file,d.to || d.callee_symbol || d.callee,d.to_declaration ?? (d.callee_symbol ? to.line : undefined));
            if (kind === 'result') link(callee,caller,row);
            else link(caller,callee,row);
        } else if (d.state && d.operation) {
            const owner = d.from || d.owner;
            const scope = owner?.includes('::') ? owner.slice(0, owner.lastIndexOf('::')) : owner;
            const declaration = d.state_declaration || (d.declaration?.file && d.declaration);
            const identity = declaration ? [declaration.file, declaration.line, d.state] : [file, scope, d.state];
            link(method(file, owner,origin), node(JSON.stringify(identity), d.state, declaration?.file || file, 'state'), row);
        } else if (d.related_to) {
            const related = method(d.related_to.file, d.related_to.symbol);
            const subject = method(file, d.symbol);
            if (d.reason === 'caller') link(subject, related, row);
            else link(related, subject, row);
        } else if ((d.from || d.caller) && effects.has(kind)) {
            const source = method(file,d.from || d.caller,origin);
            if (compact) {
                source.rows.push(row);
                continue;
            }
            const name = d.name || d.output || d.callee || effects.get(kind);
            const key = JSON.stringify([file, row.line, kind, name]);
            link(source, node(key, name, file, kind), row);
        } else if (kind !== 'docs' && (d.from || d.owner || d.symbol)) {
            method(file, d.from || d.owner || d.symbol,origin).rows.push(row);
        } else {
            node(row.id, label, file, kind).rows.push(row);
        }
    }
    return {nodes:[...nodes.values()], links:[...links.values()]};
}

const W = 204, H = 68, stepX = W+106, stepY = H+78;

function pathLayout(count,width,height) {
    const across = (width-42)/(W+(count-1)*stepX);
    const down = (height-32)/(H+(count-1)*stepY);
    return across < 1 && down > across ? 'vertical' : 'layers';
}

// Longest-path ranks. Break a cycle at its first remaining vertex, keeping
// the original link direction for the renderer and the evidence panel.
function ranked(nodes, neighbours) {
    const waiting = new Set(nodes), ready = [], columns = [];
    for (const n of nodes) {
        n.rank = 0;
        n.degree = neighbours.get(n).incoming.length;
        if (!n.degree) ready.push(n);
    }
    let i = 0;
    while (waiting.size) {
        const n = ready[i] || waiting.values().next().value;
        if (ready[i]) i++;
        waiting.delete(n);
        (columns[n.rank] ??= []).push(n);
        const {incoming,outgoing} = neighbours.get(n);
        for (const {to} of outgoing) {
            if (waiting.has(to) && !--to.degree) ready.push(to);
        }
        for (const edge of [...incoming,...outgoing]) {
            const other = edge.from === n ? edge.to : edge.from;
            if (waiting.has(other)) other.rank = Math.max(other.rank,n.rank+1);
        }
    }
    return columns;
}

// Each skipped layer reserves a short horizontal (vertical) corridor for
// the link. Include these slots in both passes of barycentric ordering.
function layers(group, neighbours, vertical) {
    const columns = ranked(group.nodes,neighbours);
    for (const e of group.links) {
        const step = Math.sign(e.to.rank-e.from.rank);
        if (!step) continue;
        for (let i=e.from.rank+step; i!==e.to.rank; i+=step) {
            const slot = {};
            columns[i].push(slot);
            e.via.push(slot);
        }
    }
    columns.forEach(col => col.forEach((v,i) => {
        v.position = i;
        v.before = [];
        v.after = [];
    }));
    for (const {from,to,via} of group.links) {
        const path = [from,...via,to];
        if (from.rank > to.rank) path.reverse();
        for (let i=1; i<path.length && from!==to; i++) {
            path[i-1].after.push(path[i]);
            path[i].before.push(path[i-1]);
        }
    }
    function sort(layer,side) {
        for (const v of layer) {
            const near = v[side];
            v.order = near.length ? near.reduce((sum,n) => sum+n.position,0)/near.length : v.position;
        }
        layer.sort((a,b) => a.order-b.order).forEach((n,i) => n.position = i);
    }
    for (let i=1; i<columns.length; i++) sort(columns[i],'before');
    for (let i=columns.length-2; i>=0; i--) sort(columns[i],'after');
    const widest = Math.max(...columns.map(c => c.length));
    columns.forEach((col,i) => col.forEach((p,j) => {
        const cross = j + (widest - col.length)/2;
        p.x = vertical ? cross*(W+36) : i*stepX;
        p.y = vertical ? i*stepY : cross*(H+30);
        delete p.before;
        delete p.after;
    }));
    return columns.flat();
}

// Concentric ellipses group neighbours by distance to the busiest node.
// The radius leaves one card diagonal between both rings and siblings.
function radial(nodes, neighbours) {
    const degree = n => neighbours.get(n).all.size;
    const hub = nodes.reduce((a,b) => degree(a) >= degree(b) ? a : b);
    const visited = new Set([hub]);
    hub.angle = 0;
    let ring = [hub], radius = 0;
    while (ring.length) {
        const next = [];
        for (const n of ring) {
            n.x = Math.cos(n.angle)*radius*(W+30);
            n.y = Math.sin(n.angle)*radius*(H+40);
            const first = next.length;
            for (const other of neighbours.get(n).all) {
                if (visited.has(other)) continue;
                visited.add(other);
                next.push(other);
            }
            for (let i=first; i<next.length; i++) {
                next[i].angle = n.angle;
                next[i].offset = i-(first+next.length-1)/2;
            }
        }
        if (!next.length) break;
        const inner = !radius;
        radius = Math.max(radius+1.42,next.length>1 ? .71/Math.sin(Math.PI/next.length) : 0);
        const gap = 2*Math.asin(.71/radius);
        // Centre sibling groups on the parent's angle, resolving crowding
        // clockwise and reserving space for the seam with the first card.
        next.forEach((n,i) => {
            const angle = inner ? 2*Math.PI*i/next.length : n.angle+n.offset*gap;
            n.angle = i ? Math.max(angle,next[i-1].angle+gap) : angle;
            n.angle = Math.min(n.angle,next[0].angle+2*Math.PI-(next.length-i)*gap);
        });
        ring = next;
    }
    return nodes;
}

function route(e, mode) {
    const {from:a,to:b,offset} = e;
    if (a === b) {
        const x = a.x+W, y = a.y+H/2+offset;
        e.path = `M${x} ${y-10} C${x+48} ${y-28} ${x+48} ${y+28} ${x} ${y+10}`;
        e.badge = [x+36,y];
        return;
    }
    if (mode === 'radial') {
        const dx = b.x-a.x, dy = b.y-a.y;
        const t = .5/Math.max(Math.abs(dx)/W,Math.abs(dy)/H);
        const x = a.x+W/2+dx*t, y = a.y+H/2+dy*t;
        const tx = b.x+W/2-dx*t, ty = b.y+H/2-dy*t;
        const bend = 2*offset/Math.hypot(dx,dy)*(a.key<b.key ? 1 : -1);
        const mx = (x+tx)/2, my = (y+ty)/2;
        e.path = `M${x} ${y} Q${mx-dy*bend} ${my+dx*bend} ${tx} ${ty}`;
        e.badge = [mx-dy*bend/2,my+dx*bend/2];
        return;
    }
    const vertical = mode === 'vertical';
    const direction = Math.sign(b.rank-a.rank);
    const port = (n,sign) => vertical ? [n.x+W/2+offset,n.y+H/2+sign*H/2]
        : [n.x+W/2+sign*W/2,n.y+H/2+offset];
    let [x,y] = port(a,direction);
    e.path = `M${x} ${y}`;
    for (const p of [...e.via,b]) {
        const [tx,ty] = port(p,-direction);
        const mx = (x+tx)/2, my = (y+ty)/2;
        e.path += vertical ? ` C${x} ${my} ${tx} ${my} ${tx} ${ty}` : ` C${mx} ${y} ${mx} ${ty} ${tx} ${ty}`;
        if (p === (e.via[0] || b)) {
            e.badge = e.relation ? [mx,vertical ? my+offset : my]
                : [x+(tx-x)*(vertical ? .216 : .342),y+(ty-y)*(vertical ? .342 : .216)];
        }
        if (p !== b) {
            [x,y] = port(p,direction);
            e.path += ` L${x} ${y}`;
        }
    }
}

function layout({nodes,links},mode='layers') {
    const neighbours = new Map(nodes.map(n => [n,{incoming:[],outgoing:[],all:new Set()}]));
    const pairs = new Map();
    for (const e of links) {
        e.via = [];
        neighbours.get(e.from).outgoing.push(e);
        neighbours.get(e.to).incoming.push(e);
        neighbours.get(e.from).all.add(e.to);
        neighbours.get(e.to).all.add(e.from);
        const key = JSON.stringify([e.from.key,e.to.key].sort());
        if (!pairs.has(key)) pairs.set(key,[]);
        pairs.get(key).push(e);
    }
    for (const pair of pairs.values()) {
        const gap = pair.length>2 && !pair.some(e=>e.relation) ? 14 : 22;
        pair.forEach((e,i) => e.offset = (i-(pair.length-1)/2)*gap);
    }
    const groups = [], visited = new Set(), isolated = [];
    for (const n of nodes) {
        if (visited.has(n)) continue;
        if (!neighbours.get(n).all.size) { isolated.push(n); continue; }
        const group = {nodes:[n],links:[]};
        visited.add(n);
        for (const item of group.nodes) {
            const {incoming,outgoing,all} = neighbours.get(item);
            item.tone = incoming.length ? 'target' : 'source';
            group.links.push(...outgoing);
            for (const neighbour of all) {
                if (visited.has(neighbour)) continue;
                visited.add(neighbour);
                group.nodes.push(neighbour);
            }
        }
        group.points = mode === 'radial' ? radial(group.nodes,neighbours) : layers(group,neighbours,mode==='vertical');
        groups.push(group);
    }
    if (isolated.length) {
        const cols = Math.min(isolated.length,Math.max(groups.length ? 4 : 1,Math.ceil(Math.sqrt(isolated.length))));
        isolated.forEach((n,i) => {
            n.x = (i%cols)*(W+22);
            n.y = Math.floor(i/cols)*(H+24);
        });
        groups.push({points:isolated,links:[]});
    }
    let area = 0, width = 0, height = 0, x = 0, y = 0;
    for (const g of groups) {
        const xs = g.points.map(n => n.x), ys = g.points.map(n => n.y);
        g.left = Math.min(...xs);
        g.top = Math.min(...ys);
        g.width = Math.max(...xs)-g.left+W+(g.links.some(e => e.from===e.to) ? 54 : 0);
        g.height = Math.max(...ys)-g.top+H;
        area += g.width*g.height;
        width = Math.max(width,g.width);
    }
    const limit = Math.max(width,Math.sqrt(area*1.6));
    for (const g of groups) {
        if (x && x+g.width>limit) { x = 0; y = height+42; }
        for (const point of g.points) {
            point.x += x-g.left;
            point.y += y-g.top;
        }
        width = Math.max(width,x+g.width);
        height = Math.max(height,y+g.height);
        x += g.width+56;
        for (const e of g.links) route(e,mode);
    }
    return {width,height};
}

function argumentsFor(fields) {
    const args = {};
    for (const field of fields) {
        const {name, type, value, disabled} = field;
        if (!name || name === 'project_path' || disabled) continue;
        if (type === 'checkbox') args[name] = field.checked;
        else if (value.trim()) args[name] = type === 'number' || name === 'behavior_version' ? Number(value) : value.trim();
    }
    return args;
}

function neighboursFor(item, args, direction) {
    const query = {level:'symbol',path:item.file,symbol:item.symbol,line:item.declaration,
        direction,kind:args.kind || 'all',page_size:20};
    for (const k of ['include_inferred','include_tests']) if (k in args) query[k] = args[k];
    return query;
}

function readinessText(state) {
    return {publishing:'Индекс обновляется. Повторите запрос после публикации.',
        unverified:'Ревизия карты не подтверждена.',incomplete:'Проверена часть данных.',
        ready:'Данные готовы.'}[state];
}

function description(row) {
    const {kind} = row, d = row.data || row;
    const match = d.static_match;
    const at = p => p.file + ':' + p.line;
    if (kind === 'decision' && d.schema === 2) {
        const lines = d.branches.map(b => b.condition + ' · стр. ' + b.line + ' → стр. ' + b.action.line);
        if (d.tail.action) lines.push('Иначе · стр. ' + d.tail.action.line);
        if (d.tail.kind === 'normal_end') lines.push('Конец метода · стр. ' + d.tail.line);
        if (d.gaps.length) lines.push('Пробелы анализа — ' + d.gaps.join(', '));
        return lines.join('\n');
    }
    if (kind === 'map' && d.operations) {
        const status = {found:'найдено',ambiguous:'неоднозначно',missing:'не найдено'};
        return d.operations.map(o=>[o.operation,status[o.status],o.line && 'строка '+o.line,o.owner]
            .filter(Boolean).join(' · ')).join('\n');
    }
    if (kind === 'diagnostic') {
        const checks = {sha256:'Совпал SHA-256 исходника',git_head:'Текущая ревизия Git',declared:'Заявленная ревизия экспорта',
            unverified:'Ревизия не подтверждена'};
        return [checks[d.verification],d.message && 'Текст анализатора · ' + d.message].filter(Boolean).join('\n');
    }
    if (kind === 'scenario' && d.effect) {
        const entry = d.entry_kind === 'root' ? 'Нет входящих вызовов в индексе' : 'Вход · ' + (terminals[d.entry_kind] || d.entry_kind);
        const start = d.entry_line && d.entry_line !== d.declaration ? entry + ' · ' + row.file + ':' + d.entry_line : entry;
        const priority = {high:'Высокий',medium:'Средний',low:'Низкий'}[d.priority];
        return [priority && priority + ' приоритет',start,...d.steps.map(s => at(s) + ' → ' + s.to.symbol),
            effectName(d.effect) + ' · ' + at(d.effect),d.reason].filter(Boolean).join('\n');
    }
    if (kind === 'async') {
        return 'Примерная связь · ' + d.relation + (row.to ? '' : '\nУказано место вызова. Объявление цели неизвестно.');
    }
    if (match) return ['Сопоставление с кодом · ' + match.level,match.reason,
        ...(match.steps || []).map(s => at(s) + ' → ' + at(s.to) + ' · ' + s.kind + ' · ' + s.provenance)].join('\n');
    if (kind === 'subsystem') return [d.basis,'Файлов ' + d.files + ' · внутренних связей ' + d.internal_links,...(d.samples || [])].join('\n');
    if (kind === 'return' || kind === 'exception') {
        const name = kind === 'return' ? 'Возврат' : 'Исключение';
        const value = d.returned && d.result ? d.returned + ' → ' + d.result : d.exception || d.result || d.name;
        return [value ? name + ' · ' + value : name,
            ...(d.via || []).map(s => typeof s === 'string' ? s : s.file ? s.symbol + ' · ' + at(s) : s.input)].join('\n');
    }
    if (d.handler) return 'Обработчик ' + d.handler.symbol + ' · ' + at(d.handler) +
        (d.subscription ? '\nПодписка ' + at(d.subscription) : '');
    return d.reason || d.basis;
}

function nodeTitle({name}) {
    const path = name.replace(/\/$/,'');
    return path === '.' ? 'Корень проекта' : path.split('/').pop().split('::').pop();
}

function nodeCaption(n) {
    const at = n.location || n.declaration;
    return n.file.split('/').pop() + (at ? ':' + at : '') + (n.column ? ':' + n.column : '');
}

// Pin each page to the generation observed before the query. A later info
// response can invalidate it but cannot promote it to a newer snapshot.
async function indexedPage(api, query, expected, current = () => true) {
    let {generation} = await api('info');
    if (!current()) return;
    if (expected !== undefined && generation !== expected) return {stale:true};
    if (generation == null) {
        // A fresh server starts indexing on its first architecture request.
        await api('call',{name:'get_architecture',arguments:{page_size:1}});
        generation = (await api('info')).generation;
        if (!current()) return;
        if (generation == null) throw Error('Индекс ещё не готов. Обновите запрос.');
    }
    const response = await api('call',query);
    if (!current()) return;
    const latest = await api('info');
    return {response,generation,stale:generation !== latest.generation};
}

function snapshotId(id) {
    if (typeof id !== 'string' || !/^[a-f0-9]{64}$/.test(id)) throw Error('Некорректный идентификатор снимка.');
    return id;
}

function projectApi(query, request = fetch) {
    const ids = query.getAll('snapshot');
    return async (endpoint, data, signal) => {
        const headers = {};
        if (ids.length > 1) throw Error('Укажите один идентификатор снимка.');
        if (ids.length) headers['X-CodeWaymark-Snapshot'] = snapshotId(ids[0]);
        const options = {headers, signal, cache:'no-store'};
        if (data) {
            headers['Content-Type'] = 'application/json';
            options.method = 'POST';
            options.body = JSON.stringify(data);
        }
        const response = await request('./api/' + endpoint, options);
        const body = await response.json();
        if (!response.ok || body.error) throw Error(body.error || response.statusText);
        return body;
    };
}

async function importRepository(api, url, revision, signal) {
    url = url.trim();
    revision = revision.trim();
    if (!/^https:\/\/(?:github\.com|gitlab\.com|bitbucket\.org)\/[^/?#\\\s]+(?:\/[^/?#\\\s]+)+\/?$/i.test(url)) {
        throw Error('Укажите HTTPS-адрес публичного репозитория без пароля, токена и параметров.');
    }
    const args = revision ? {url, revision} : {url};
    const report = await api('call', {name:'import_repository',arguments:args}, signal);
    signal?.throwIfAborted();
    return {...report, href:'./?snapshot='+snapshotId(report.snapshot_id)};
}

if (typeof module !== 'undefined') module.exports = {graph, layout, argumentsFor, neighboursFor, description, readinessText, indexedPage, nodeTitle, nodeCaption, pathLayout, projectApi, importRepository};
else start();

function start() {
    const $ = id => document.getElementById(id);
    const query = new URLSearchParams(location.search);
    const api = projectApi(query);
    $('original-project').hidden = !query.has('snapshot');
    const tools = {
        get_architecture:['Архитектура','graph','Выберите подсистему на графе, чтобы открыть её файлы. На уровне символов нажмите + у метода для просмотра соседей.'],
        discover_flows:['Сценарии','route','Найдите пути от входа до эффекта. Поля можно оставить пустыми. Выберите запись, чтобы посмотреть путь или сохранить поток.'],
        build_flow:['Поток данных','flow','Укажите точку входа. На графе нажмите + у метода, чтобы раскрыть связи, или выберите метод для поиска по направлению.'],
        analyze_async:['Асинхронность','pulse','Постройте примерный граф асинхронных вызовов для файла или каталога. Для отдельного метода укажите файл и символ.'],
        get_feature:['Поиск по функции','search','Найдите реализацию, тесты и документацию, связанные с задачей.'],
        trace_flow:['Пути вызовов','route','Постройте пути от метода до указанной цели или всех доступных методов.'],
        get_context:['Контекст кода','code','Укажите файл, символ или задачу. Для анализа значения нужны файл и символ.'],
        analyze_changes:['Влияние правок','diff','Сравнение с Git HEAD и поиск зависимых участков кода.'],
        audit_flows:['Сверка карт','check','Отладка по описанным вручную шагам сценария. Для построения графа карта не требуется.'],
        inspect_sarif:['Диагностика SARIF','check','Укажите путь к готовому отчёту SARIF 2.1.0 в проекте. По умолчанию показываются замечания с проверенной привязкой к исходникам.'],
        inspect_trace:['Трасса OTLP','pulse','Наблюдаемые вызовы из файла OpenTelemetry в проекте.']
    };
    const paths = {
        graph:'M9 3h6v6H9z M3 15h6v6H3z M15 15h6v6h-6z M12 9v3H6v3m6-3h6v3',
        flow:'M3 4h6v6H3z M15 14h6v6h-6z M9 7h6a4 4 0 0 1 4 4 M15 17H9a4 4 0 0 1-4-4',
        route:'M7 6a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0 M22 18a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0 M7 6h10a3 3 0 0 1 0 6H7a3 3 0 0 0 0 6h10',
        code:'m7 6-6 6 6 6m10-12 6 6-6 6M14 4l-4 16',
        diff:'M6 3a3 3 0 1 0 .1 0M18 15a3 3 0 1 0 .1 0M6 9v12m12-6V3m-4 4 4-4 4 4M6 9c0 6 6 6 10 8',
        check:'M16 4h4v17H4V4h4m0-2h8v5H8z M8 13l3 3 5-6',
        pulse:'M2 12h5l3-9 4 18 3-9h5', refresh:'M20 5v5h-5m5 0a8 8 0 1 0-.5 6',
        settings:'M9 4l1-2h4l1 2 2 1 2-.3 2 3.5-1.6 2v3.6l1.6 2-2 3.5-2-.3-2 1-1 2h-4l-1-2-2-1-2 .3-2-3.5 1.6-2v-3.6L3 8.2l2-3.5L7 5z M16 12a4 4 0 1 1-8 0 4 4 0 1 1 8 0',
        search:'M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 1 1 15 0m-2 5.5 5 5',
        download:'M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5',
        back:'M20 12H4m7-7-7 7 7 7',
        folder:'M2 5h8l2 3h10v12H2z', terminal:'m4 6 6 6-6 6m8 0h8',
        sliders:'M3 7h4m4 0h10M3 17h10m4 0h4M11 7a2 2 0 1 1-4 0 2 2 0 1 1 4 0m6 10a2 2 0 1 1-4 0 2 2 0 1 1 4 0',
        list:'M8 5h13M8 12h13M8 19h13M3 5h.3M3 12h.3M3 19h.3',
        info:'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M12 16v-5m0-4v.5',
        play:'M6 3v18l15-9z', close:'M5 5l14 14m0-14L5 19', plus:'M4 12h16M12 4v16', minus:'M4 12h16',
        fit:'M3 9V3h6m6 0h6v6m0 6v6h-6m-6 0H3v-6',
        module:'m12 2 9 5v10l-9 5-9-5V7z M3 7l9 5 9-5m-9 5v10',
        file:'M5 3h9l5 5v13H5z M14 3v5h5m-10 5h6m-6 4h4'
    };
    function element(tag, text, cls) {
        const node = document.createElement(tag);
        if (text !== undefined) node.textContent = text;
        if (cls) node.className = cls;
        return node;
    }
    function svg(tag, attrs, text) {
        const node = document.createElementNS('http://www.w3.org/2000/svg', tag);
        for (const [k,v] of Object.entries(attrs)) node.setAttribute(k, v);
        if (text !== undefined) node.textContent = text;
        return node;
    }
    function icon(name) {
        const image = svg('svg', {class:'icon',width:18,height:18,viewBox:'0 0 24 24','aria-hidden':'true'});
        image.append(svg('path', {d:paths[name]}));
        return image;
    }
    document.querySelectorAll('[data-icon]').forEach(n => n.append(icon(n.dataset.icon)));
    bindImport();

    function bindImport() {
        const dialog = $('repository'), form = $('import-form'), result = $('import-result');
        const submit = $('import-submit'), cancel = $('import-cancel');
        let controller;
        $('import-repository').onclick = () => dialog.showModal();
        $('import-close').onclick = () => {
            controller?.abort();
            dialog.close();
        };
        dialog.oncancel = cancel.onclick = () => controller?.abort();
        $('import-back').onclick = () => {
            result.hidden = true;
            form.hidden = false;
            $('repository-url').focus();
        };
        form.oninput = () => {
            $('import-error').textContent = $('import-status').textContent = '';
            submit.querySelector('span').textContent = 'Загрузить снимок';
        };
        function busy(pending) {
            $('import-fields').disabled = submit.hidden = pending;
            $('import-progress').hidden = cancel.hidden = !pending;
        }
        form.onsubmit = async event => {
            event.preventDefault();
            if (controller) return;
            controller = new AbortController();
            busy(true);
            $('import-error').textContent = '';
            $('import-status').textContent = 'Загружаем и проверяем снимок…';
            cancel.focus();
            try {
                const report = await importRepository(api, $('repository-url').value, $('repository-revision').value, controller.signal);
                showImport(report);
                $('import-status').textContent = '';
                submit.querySelector('span').textContent = 'Загрузить снимок';
                form.hidden = true;
                result.hidden = false;
                $('import-summary').focus();
            } catch (error) {
                $('import-status').textContent = controller.signal.aborted ? 'Запрос отменён.' : '';
                if (!controller.signal.aborted) {
                    $('import-error').textContent = error instanceof TypeError ? 'Нет связи с сервером. Повторите попытку.' : error.message;
                }
                submit.querySelector('span').textContent = 'Повторить загрузку';
            } finally {
                controller = null;
                busy(false);
                if (dialog.open && !form.hidden) submit.focus();
            }
        };
    }

    function showImport(report) {
        $('import-summary').textContent = report.reused ? 'Использован готовый снимок' : 'Новый снимок готов';
        $('import-url').textContent = report.url;
        $('import-sha').textContent = report.revision;
        $('import-path').textContent = report.project_path;
        for (const key of ['tree','downloaded','indexed','parsed']) {
            $('import-'+key).textContent = report[key+'_files'];
        }
        const skipped = Object.entries(report.skipped);
        $('skip-heading').textContent = skipped.length ? 'Причины пропусков' : 'Без пропусков';
        $('import-skipped').replaceChildren(...skipped.flatMap(([reason,count]) => [element('dt',reason),element('dd',count)]));
        $('open-snapshot').href = report.href;
    }

    const names = {
        level:'Детализация', subsystem:'Подсистема', path:'Путь в проекте', file:'Файл', line:'Строка объявления',
        kind:'Тип связи', symbol:'Символ', target_file:'Целевой файл', target_symbol:'Целевой символ',
        query:'Что найти', task:'Задача', value:'Значение', direction:'Направление',
        trace_file:'Файл OTLP', max_hops:'Максимум переходов', depth:'Глубина модулей',
        include_tests:'Включить тесты', include_inferred:'Включить гипотезы', include_outcomes:'Возвраты и исключения',
        behavior_version:'Формат правил',
        report_file:'Файл SARIF',rule:'Идентификатор правила',include_unverified:'Включить без привязки к ревизии или хешу',
        include_messages:'Показать тексты стороннего анализатора',
        budget_tokens:'Лимит токенов', focus:'Приоритет поиска', page_size:'Записей на странице',
        wait_for_index:'Дождаться индекса', semantic:'Иерархия rust-analyzer', structured:'Структурированный ответ',
        source:'Источник', revision:'Ревизия (SHA)', flow:'Сценарий', drift_only:'Только расхождения',
        suggestions_only:'Только рекомендации', compare_static:'Сравнить с графом'
    };
    const choices = {
        behavior_version:{1:'1 · Полные правила возврата',2:'2 · Ветви, исключения и пробелы'},
        level:{module:'Модули', subsystem:'Подсистемы', file:'Файлы', symbol:'Символы'},
        kind:{all:'Все типы', call:'Вызовы', return:'Возвраты', exception:'Исключения', dependency:'Зависимости', state:'Состояние', dispatch:'Диспетчеризация', queue:'Очереди', event:'События', http:'HTTP', websocket:'WebSocket', rpc:'RPC'},
        direction:{forward:'Вперёд · к потребителям', backward:'Назад · к источникам'}
    };
    const examples = {file:'src/main.rs',path:'src/',symbol:'main',query:'Например, авторизация',trace_file:'trace.json',report_file:'reports/lint.sarif'};
    const advanced = ['line','wait_for_index','semantic','focus','page_size','budget_tokens'];
    let info, tool, result, lastArgs, serial = 0, mode, model, selected, reportGeneration;
    let activePath;
    const branches = new Map();
    let expansion = 0, stale = false;
    let contextMode, tipTimer, tipSequence = 0, example;
    function control(name, schema, value, required, settings = false) {
        const label = element('label');
        const types = [schema.type].flat();
        const field = element(choices[name] ? 'select' : 'input');
        field.name = name;
        field.required = required;
        field.title = schema.description || '';
        let title = name === 'depth' && !settings && tool !== 'get_architecture' ? 'Глубина обхода' : names[name];
        if (tool === 'get_context' && name === 'structured') title = contextMode === 'symbol' ? 'Список объявлений' : 'Граф и записи';
        if (tool === 'get_context' && name === 'value') title = 'Имя параметра или результата';
        const caption = element('span', (title || name) + (required ? ' *' : ''));
        if (choices[name]) {
            for (const [id,label] of Object.entries(choices[name])) field.add(new Option(label,id));
        } else if (types.includes('boolean')) {
            field.type = 'checkbox';
            field.checked = value;
            label.className = 'check';
            label.append(field, caption);
            return label;
        } else if (types.includes('integer')) {
            field.type = 'number';
            field.min = name === 'budget_tokens' && settings ? 512 : 1;
            const max = {depth:!settings && tool === 'get_architecture' ? 8 : 3, max_hops:6, budget_tokens:50000}[name];
            if (max) field.max = max;
            if (settings) field.required = true;
        } else {
            field.spellcheck = false;
            field.placeholder = examples[name] || '';
            if (tool === 'get_context') {
                field.placeholder = {task:'Слово или фраза', file:'Путь от корня проекта', symbol:'Начните вводить имя', value:'Например, request'}[name] || '';
                if (required) field.pattern = '.*\\S.*';
                field.autocomplete = 'off';
            }
        }
        if (value != null) field.value = value;
        label.append(caption, field);
        return label;
    }

    function fields(values) {
        const {properties, required = []} = info.tools.find(t => t.name === tool).inputSchema;
        const main = $('fields'), extra = element('details');
        main.replaceChildren(element('p',tools[tool][2]));
        const context = tool === 'get_context' ? contextSpec(contextMode, values.structured) : null;
        if (context) {
            const label = element('label'), select = element('select');
            select.id = 'context-mode';
            for (const [key,[title]] of Object.entries(contextModes)) select.add(new Option(title,key));
            select.value = contextMode;
            select.onchange = () => {
                const args = argumentsFor($('request').elements);
                if (select.value === 'symbol') args.symbol = args.symbol?.split('::').pop();
                choose('get_context',args,select.value);
                const form = $('request').elements;
                if (form.symbol?.value && form.file && !form.file.value) form.symbol.oninput();
            };
            label.append(element('span','Что хотите сделать?'),select);
            main.replaceChildren(label, element('p',context.hint));
        }
        if (tool === 'audit_flows') main.append(element('code', info.manifest || 'docs/flows/graph.json'));
        extra.append(element('summary','Дополнительно'));
        const defaults = {...info.settings, structured:!!context || tool === 'audit_flows', ...values};
        if (tool !== 'get_architecture') defaults.depth = values.depth;
        for (const name of context?.fields || Object.keys(names)) {
            if (!properties[name]) continue;
            if (tool === 'get_architecture' && (['direction','symbol','line'].includes(name) ||
                name === 'subsystem' && defaults.level !== 'file')) continue;
            const fixed = (tool === 'audit_flows' || tool === 'inspect_sarif') && ['source','revision'].includes(name) && info[name];
            const input = control(name, properties[name], fixed || defaults[name], (context?.required || required).includes(name));
            if (fixed) input.querySelector('input').disabled = true;
            (advanced.includes(name) ? extra : main).append(input);
        }
        main.append(extra);
        main.scrollTop = 0;
        if (tool === 'get_architecture') $('request').elements.level.onchange = () => fields(argumentsFor($('request').elements));
        if (tool === 'build_flow') {
            const form = $('request').elements;
            const sync = () => { form.behavior_version.disabled = !form.include_outcomes.checked; };
            form.include_outcomes.onchange = sync;
            sync();
        }
        if (context) bindContext();
    }

    async function suggestions(field, query, form, request) {
        const base = {page_size:24, include_tests:!!form.include_tests?.checked};
        const file = form.file?.value.trim();
        if (field === 'symbol' && form.file) {
            const args = {...base,symbol:query,structured:true};
            const matches = await api('call', {name:'get_context',arguments:args});
            const exact = contextTips(matches.rows,field,file);
            if (exact.length || request !== tipSequence) return exact;
        }
        const matches = await api('call', {name:'get_feature',arguments:{...base,query,max_hops:1}});
        return contextTips(matches.rows,field,file);
    }

    function bindContext() {
        const form = $('request').elements;
        if (form.structured) form.structured.onchange = () => fields(argumentsFor(form));
        const tips = element('div');
        tips.id = 'suggestions';
        tips.setAttribute('aria-live','polite');
        for (const field of [form.file, form.symbol].filter(Boolean)) {
            field.oninput = () => {
                if (form.line) form.line.value = '';
                clearTips();
                const query = field.value.trim();
                if (query.length < 2) return;
                const request = tipSequence;
                tipTimer = setTimeout(async () => {
                    if (!field.isConnected) return;
                    const matches = await suggestions(field.name,query,form,request).catch(() => null);
                    if (!field.isConnected || request !== tipSequence) return;
                    tips.replaceChildren(element('p', !matches ? 'Подсказки недоступны.' : matches.length ? 'Из проекта' : 'Нет подсказок. Можно ввести вручную.'));
                    for (const tip of matches || []) {
                        const name = tip.symbol?.split('::').pop();
                        const button = element('button',name || tip.file);
                        button.type = 'button';
                        if (name) button.append(element('small',tip.file + ':' + tip.line));
                        button.onclick = () => {
                            if (form.file) form.file.value = tip.file;
                            if (name) form.symbol.value = name;
                            if (form.line && tip.line) form.line.value = tip.line;
                            tips.remove();
                            (form.value || $('run')).focus();
                        };
                        tips.append(button);
                    }
                    field.parentNode.after(tips);
                }, 300);
            };
        }
        if (form.include_tests) form.include_tests.onchange = clearTips;
    }
    function clearTips() {
        clearTimeout(tipTimer);
        tipSequence++;
        $('suggestions')?.remove();
    }
    function notice(message) {
        $('notice').textContent = message;
        $('notice').hidden = !message;
    }
    function panel(details) {
        $('details').hidden = !details;
        $('request').hidden = details;
        $('params').setAttribute('aria-pressed', !details);
        $('inspect').setAttribute('aria-pressed', details);
    }
    $('params').onclick = () => panel(false);
    $('inspect').onclick = () => panel(true);
    function phoneScroll(target) {
        if (window.matchMedia('(max-width: 760px)').matches) target.scrollIntoView();
    }
    function choose(name, values = {}, category) {
        serial++;
        branches.clear();
        tool = name;
        if (name === 'get_context') {
            contextMode = category || (values.task ? 'task' : values.value ? 'value' : !values.file ? 'symbol' : values.symbol ? 'method' : 'file');
        }
        result = null;
        clearTips();
        for (const b of $('tools').children) b.setAttribute('aria-pressed', b.dataset.tool === name);
        $('title').textContent = tools[name][0];
        $('run').disabled = false;
        $('summary').textContent = name;
        $('search').value = $('elapsed').textContent = $('page').textContent = '';
        $('toolbar').hidden = $('inspect').disabled = true;
        notice('');
        panel(false);
        fields(values);
        mode = ['get_feature','analyze_changes','audit_flows','discover_flows','inspect_sarif'].includes(tool) || tool === 'get_context' && contextMode === 'symbol' ? 'list' : 'diagram';
        display();
        blank('Задайте параметры и выполните запрос.');
        if (name === 'get_context' && (!values.file && !values.task || category)) guide(serial);
    }

    async function guide(id) {
        $('blank').hidden = true;
        $('guide').hidden = false;
        const examples = $('examples');
        examples.replaceChildren(element('p','Ищем пример…'));
        const args = {level:'symbol',kind:'call',page_size:5};
        const page = await (example ??= api('call', {name:'get_architecture',arguments:args}).catch(() => null));
        if (serial !== id) return;
        const call = page?.rows.find(r => r.to && r.data?.to && r.data.bindings?.length) || page?.rows.find(r => r.to && r.data?.to);
        if (!call) {
            example = null;
            examples.replaceChildren(element('p','В индексе пока нет примера вызова. Введите запрос в параметрах.'));
            return;
        }
        const {file,line} = call.to, symbol = call.data.to, short = symbol.split('::').pop();
        const value = call.data.bindings?.[0]?.[1];
        const method = {file,line,symbol};
        examples.replaceChildren(element('code',file + ':' + line));
        function tryIt(label, values) {
            const button = element('button',label,'action');
            button.onclick = () => {
                choose('get_context',values);
                $('request').requestSubmit();
            };
            examples.append(button);
        }
        tryIt('Найти объявления ' + short, {symbol:short});
        tryIt('Показать связи ' + short, method);
        if (value) tryIt('Откуда приходит ' + value + '?', {...method,value,direction:'backward'});
    }
    function blank(message) {
        for (const part of $('content').children) part.hidden = part.id !== 'blank';
        $('blank').textContent = message;
    }
    $('request').onsubmit = e => {
        e.preventDefault();
        execute(argumentsFor($('request').elements));
    };
    async function execute(args, append = false) {
        const call = ++serial;
        clearTips();
        const before = performance.now();
        $('run').disabled = $('more').disabled = true;
        if (!append) {
            branches.clear();
            activePath = undefined;
            stale = false;
            blank(tool === 'analyze_async' ? 'Строим граф асинхронных вызовов…' : 'Получаем данные…');
            $('summary').textContent = tool;
            $('toolbar').hidden = $('inspect').disabled = true;
            $('elapsed').textContent = $('page').textContent = $('search').value = '';
            $('operations').setAttribute('aria-pressed','false');
            $('audit-filter').value = '';
            $('details').replaceChildren();
            $('text').textContent = $('raw').textContent = '';
            $('list').replaceChildren();
            result = null;
            display();
            panel(false);
        }
        notice('');
        phoneScroll($('title'));
        try {
            const query = {name:tool, arguments:args};
            const indexed = ['get_architecture','build_flow','trace_flow','discover_flows','analyze_async'].includes(tool);
            const page = indexed ? await indexedPage(api,query,append ? reportGeneration : undefined,() => call === serial)
                : {response:await api('call',query)};
            if (call !== serial) return;
            if (append && (page.stale || stale)) return invalidate();
            const {response} = page;
            if (append) response.rows = result.rows.concat(response.rows);
            else {
                lastArgs = args;
                reportGeneration = page.generation;
            }
            result = response;
            if ('text' in result) mode = 'text';
            else if (mode === 'text' || mode === 'raw' && !append) mode = tool === 'analyze_async' || tool === 'get_context' && args.file ? 'diagram' : 'list';
            selected = null;
            panel(false);
            $('inspect').disabled = true;
            $('elapsed').textContent = Math.round(performance.now()-before) + ' мс';
            $('toolbar').hidden = !result.rows;
            $('more').hidden = !result.next_cursor;
            if (tool === 'audit_flows' && result.rows) auditFilter(result.rows);
            $('page').textContent = result.rows ? `Записей ${result.rows.length} из ${result.total}` : 'Текстовый ответ';
            const notes = result.notes || [];
            const messages = tool === 'audit_flows' ? auditNotes(notes) : notes;
            notice([readinessText(result.readiness) || (result.incomplete && 'Данные неполные.'), ...messages].filter(Boolean).join('\n'));
            updateID++;
            if (page.stale) return invalidate();
            display();
            if (indexed) status('Индекс готов',true);
            else updateStatus();
        } catch (e) {
            if (call !== serial) return;
            notice(e.message);
            if (!append) {
                if (e.message.includes('line')) $('fields').querySelector('details').open = true;
                blank('Проверьте параметры запроса.');
            }
        } finally {
            if (call === serial) {
                $('run').disabled = false;
                $('more').disabled = stale;
            }
        }
    }
    $('more').onclick = () => execute({...lastArgs, cursor:result.next_cursor}, true);
    $('refresh').onclick = () => !info ? init() : result ? execute(lastArgs) : $('request').requestSubmit();
    $('settings').onclick = () => {
        $('root').textContent = info.root;
        $('defaults').replaceChildren(...['depth','max_hops','budget_tokens','include_tests','include_inferred']
            .map(key => control(key,{type:typeof info.settings[key] === 'number' ? 'integer' : 'boolean'},info.settings[key],false,true)));
        $('config-error').textContent = '';
        $('preferences').showModal();
    };
    $('close').onclick = () => $('preferences').close();
    $('config').onsubmit = async e => {
        e.preventDefault();
        try {
            const current = argumentsFor($('request').elements);
            info.settings = await api('settings', argumentsFor($('config').elements));
            $('preferences').close();
            fields({...current, ...info.settings});
            panel(false);
        } catch (e) { $('config-error').textContent = e.message; }
    };

    function auditFilter(rows) {
        const filter = $('audit-filter'), current = filter.value;
        const counts = coverageGroups(rows);
        filter.replaceChildren(new Option('Все загруженные · ' + rows.length,''));
        for (const [key,label] of Object.entries(coverageNames)) {
            if (counts[key]) filter.add(new Option(label + ' · ' + counts[key],key));
        }
        filter.value = current;
    }
    $('audit-filter').onchange = () => display();

    function siteLabel(row) {
        return row.file + ':' + row.line + (row.kind === 'async' ? ':' + row.data.column : '');
    }
    function record(row) {
        const card = element('button',undefined,'record');
        const d = row.data;
        if (row.kind === 'map' && d.coverage) {
            card.classList.add('audit');
            card.append(element('strong',d.flow + ' · ' + d.step + ' · ' + d.contract),
                element('span',coverageNames[d.coverage],d.coverage),
                element('p',d.reason), element('code',d.source));
            if (d.drift) card.append(element('p',driftDetails(d),'drift'));
            if (d.operations) card.append(element('p',description(row),'reason'));
        } else if (row.kind === 'scenario' || row.kind === 'async') {
            const tag = row.kind === 'scenario' ? effectName(d.effect) : asyncRelations[d.relation];
            card.classList.add('finding');
            card.append(element('strong',row.label),element('code',siteLabel(row)),element('span',tag),
                element('p',description(row),'reason'));
        } else {
            card.append(element('strong',row.label), element('code',row.file + ':' + row.line),
                element('span',row.kind + ' · ' + row.provenance, row.provenance === 'inferred' ? 'inferred' : ''));
            const text = description(row);
            if (text) card.append(element('p',text,'reason'));
        }
        card.onclick = () => inspect({name:row.label, file:row.file, kind:row.kind,
            symbol:row.kind === 'scenario' || row.kind === 'async' ? d.from : d?.symbol, rows:[row]},card);
        return card;
    }
    function supportsExpansion() {
        return ['build_flow','trace_flow','discover_flows','analyze_async'].includes(tool) || tool === 'get_architecture' && lastArgs.level === 'symbol';
    }
    function expandable(n) {
        return !stale && n.kind === 'symbol' && n.key && n.symbol && n.symbol !== '<module>' &&
            supportsExpansion() && contextTarget(n).symbol;
    }
    async function expand(item, action) {
        const call = serial, request = ++expansion, key = item.key, branch = branches.get(key);
        const current = () => call === serial && request === expansion && mode === 'diagram' && !stale;
        if (action === 'collapse') branches.delete(key);
        else {
            const more = action === 'more', direction = more ? branch.direction : action;
            const args = neighboursFor(item,lastArgs,direction);
            if (more) args.cursor = branch.next_cursor;
            $('expansion-status').textContent = 'Ищем связи…';
            try {
                const checked = await indexedPage(api,{name:'get_architecture',arguments:args},reportGeneration,current);
                if (!current()) return;
                if (checked.stale) return invalidate();
                const page = checked.response;
                branches.set(key,{...page,direction,rows:more ? branch.rows.concat(page.rows) : page.rows});
            } catch (e) {
                if (current()) $('expansion-status').textContent = e.message;
                return;
            }
        }
        const before = new Set(model.links.map(e => e.id));
        display(item);
        const all = $('search').value.trim() ? graph(result.rows,false,branches) : model;
        const visible = new Set(all.nodes.map(n => n.key));
        for (const k of branches.keys()) if (!visible.has(k)) branches.delete(k);
        if (action !== 'collapse' && $('expansion-status') &&
            model.links.every(e => before.has(e.id))) {
            $('expansion-status').textContent += ' Новых связей на графе нет.';
        }
    }
    function inspect(item, control, keep = false) {
        expansion++;
        selected?.classList.remove('selected');
        selected = control;
        selected.classList.add('selected');
        const details = $('details');
        details.replaceChildren(element('h3',item.name || `${item.from.name} → ${item.to.name}`));
        if (item.file) details.append(element('code',item.file));
        if (expandable(item)) {
            const branch = branches.get(item.key), actions = element('div',undefined,'neighbours');
            const choices = {incoming:'Входящие',outgoing:'Исходящие',both:'Оба направления'};
            if (branch) choices.collapse = 'Свернуть';
            if (branch?.next_cursor) choices.more = 'Ещё связи';
            const status = element('p',branch ? choices[branch.direction] + ' · записей ' + branch.rows.length +
                ' из ' + branch.total + '. ' + (branch.notes || []).join(' ') : 'Добавить связи к графу');
            status.id = 'expansion-status';
            status.setAttribute('role','status');
            for (const [action,text] of Object.entries(choices)) {
                const button = element('button',text,'action');
                button.dataset.expand = action;
                button.setAttribute('aria-pressed',branch?.direction === action);
                button.onclick = () => expand(item,action);
                actions.append(button);
            }
            details.append(status,actions);
        }
        function open(label, name, args) {
            const button = element('button',label,'action');
            button.onclick = () => {
                choose(name,{...args,include_tests:lastArgs.include_tests ?? info.settings.include_tests});
                $('request').requestSubmit();
            };
            details.append(button);
        }
        if (item.kind === 'docs') {
            open('Найти упоминания','get_context',{task:item.rows[0].data.symbol});
        } else if (item.kind === 'subsystem') {
            const summary = item.rows.find(r => r.kind === 'subsystem');
            if (summary) details.append(element('p',description(summary),'reason'));
            open('Файлы подсистемы','get_architecture',{level:'file',subsystem:item.name,
                include_inferred:lastArgs.include_inferred,path:lastArgs.path,kind:lastArgs.kind});
        } else if (item.kind === 'module' && item.name !== '.') {
            open('Показать файлы','get_architecture',{level:'file',path:item.name});
        } else if (item.file && item.kind !== 'module') {
            const args = item.location ? {file:item.file} : contextTarget(item);
            if (item.kind === 'scenario' || item.kind === 'async' && !item.key) {
                const one = element('button','Показать на графе','action');
                one.onclick = () => {
                    activePath = item.rows[0].id;
                    mode = 'diagram';
                    branches.clear();
                    display();
                    panel(false);
                };
                details.append(one);
            }
            if (args.symbol) {
                open('Контекст метода','get_context',args);
                const options = item.kind === 'scenario' ? {max_hops:lastArgs.max_hops,include_inferred:lastArgs.include_inferred} : {};
                open('Построить поток','build_flow',{...args,...options});
                if (tool !== 'analyze_async') open('Граф асинхронных вызовов','analyze_async',{path:args.file,symbol:args.symbol,line:args.line});
            }
            open('Контекст файла','get_context',{file:args.file});
        }
        for (const row of item.rows) {
            const entry = element('details');
            entry.open = item.rows.length === 1;
            const summary = element('summary',row.label);
            summary.append(element('small',row.kind + ' · ' + row.provenance));
            entry.append(summary,element('code',siteLabel(row)));
            if (row.to) entry.append(element('code',`→ ${row.to.file}:${row.to.line}`));
            const text = description(row);
            if (text && row.kind !== 'map') entry.append(element('p',text,'reason'));
            if (row.kind === 'map' && row.data.coverage) {
                const d = row.data;
                entry.append(element('strong',coverageNames[d.coverage]),element('p',d.reason),
                    element('code',d.origin + ' → ' + d.target + ' · ' + d.kind));
                if (d.proof) entry.append(element('pre',d.proof));
                if (d.operations) entry.append(element('p',text,'reason'));
                if (d.drift) entry.append(element('p',driftDetails(d),'drift'));
                if (d.suggestion) entry.append(element('pre',JSON.stringify(d.suggestion,null,2)));
            } else if (row.data) entry.append(element('pre',JSON.stringify(row.data,null,2)));
            details.append(entry);
        }
        $('inspect').disabled = false;
        panel(true);
        details.scrollTop = 0;
        if (!keep) phoneScroll($('panels'));
    }
    function display(anchor) {
        expansion++;
        if (!anchor && selected) {
            selected = null;
            $('inspect').disabled = true;
            panel(false);
        }
        $('views').hidden = !result?.rows;
        for (const b of $('views').children) {
            b.setAttribute('aria-pressed', b.dataset.view === mode);
            b.disabled = !result?.rows && b.dataset.view !== 'raw';
        }
        if (!result) return;
        if (mode === 'text') {
            $('summary').textContent = tool === 'get_context' ? 'Код и документация' : 'Текстовый отчёт';
            $('text').textContent = result.text;
            $('text').scrollTop = 0;
            for (const part of $('content').children) part.hidden = part.id !== 'text';
            return;
        }
        const term = $('search').value.toLowerCase().trim();
        const filter = $('audit-filter');
        filter.hidden = tool !== 'audit_flows' || mode === 'raw' || filter.options.length < 2;
        const isolated = mode === 'diagram' && activePath;
        $('all-paths').hidden = !isolated;
        const rows = (result.rows || []).filter(r => (!isolated || r.id === isolated) && (filter.hidden || !filter.value || r.data.coverage === filter.value)
            && (!term || JSON.stringify(r).toLowerCase().includes(term)));
        $('searchbar').hidden = mode === 'raw';
        if (result.rows) {
            const canFold = tool === 'build_flow' && rows.some(r => !r.to && effects.has(r.kind));
            $('operations').hidden = !canFold || mode !== 'diagram';
            const fold = canFold && $('operations').getAttribute('aria-pressed') !== 'true';
            model = graph(rows,fold,mode === 'diagram' ? branches : undefined);
            $('summary').textContent = `Узлов ${model.nodes.length} · Связей ${model.links.length} · Записей ${rows.length}`;
            if (tool === 'audit_flows') $('summary').textContent = mode === 'raw' ? 'Загружено шагов · ' + result.rows.length
                : 'Показано ' + rows.length + ' из ' + result.rows.length + ' загруженных';
        }
        if (!rows.length && mode !== 'raw') {
            if (term) return blank('Совпадений нет среди загруженных записей.');
            if (tool === 'get_context' && contextMode === 'symbol') return blank('Объявлений нет. Укажите точное имя из подсказок или включите тесты.');
            return blank('Нет записей по этому запросу.');
        }
        for (const part of $('content').children) part.hidden = part.id !== mode;
        if (mode === 'raw') $('raw').textContent = JSON.stringify(result,null,2);
        if (mode === 'list') $('list').replaceChildren(...rows.map(record));
        if (mode === 'diagram') draw(anchor);
    }
    $('all-paths').onclick = () => { activePath = undefined; branches.clear(); display(); };
    for (const button of $('views').children) button.onclick = () => { mode = button.dataset.view; display(); };
    $('search').oninput = () => display();
    $('operations').onclick = () => {
        const toggle = $('operations');
        toggle.setAttribute('aria-pressed',toggle.getAttribute('aria-pressed') !== 'true');
        display([...groups.keys()].find(item => item.key && groups.get(item) === selected));
    };

    const groups = new Map();
    function highlight(item) {
        const near = new Set([item]);
        if (item?.from) {
            near.add(item.from);
            near.add(item.to);
        } else if (item) {
            for (const e of model.links) {
                if (e.from !== item && e.to !== item) continue;
                near.add(e);
                near.add(e.from);
                near.add(e.to);
            }
        }
        world.classList.toggle('tracing',!!item);
        for (const [key,control] of groups) control.classList.toggle('near',near.has(key));
    }
    function interactive(item, cls, label) {
        const group = svg('g',{class:cls,role:'button',tabindex:0,'aria-label':label});
        groups.set(item,group);
        group.append(svg('title',{},label));
        group.onpointerenter = () => highlight(item);
        group.onpointerleave = () => highlight(null);
        group.onfocus = () => {
            if (!group.matches(':focus-visible')) return;
            highlight(item);
            const box = group.getBoundingClientRect(), view = map.getBoundingClientRect();
            if (box.left<view.left || box.right>view.right || box.top<view.top || box.bottom>view.bottom) {
                left += view.x + (view.width-box.width)/2 - box.x;
                top += view.y + (view.height-box.height)/2 - box.y;
                move();
            }
        };
        group.onblur = () => highlight(null);
        group.onclick = () => inspect(item,group);
        group.onkeydown = e => {
            if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); inspect(item,group); }
        };
        return group;
    }
    function edge(item) {
        const {from:a,to:b,inferred,count,path,badge:[cx,cy]} = item;
        const label = (item.relation ? item.relation + ' · ' : '') + `${a.name} → ${b.name} · ${count}`;
        const group = interactive(item,'link' + (inferred ? ' guess' : ''),label);
        const line = svg('path',{d:path,'marker-end':inferred ? 'url(#hypothesis)' : 'url(#arrow)'});
        group.append(svg('path',{class:'hit',d:path}),line);
        const badge = item.relation || (count > 1 ? String(count) : '');
        if (badge) {
            const size = badge.length * 8 + 14;
            group.append(svg('rect',{x:cx-size/2,y:cy-10,width:size,height:20,rx:9}),
                svg('text',{x:cx,y:cy+4,'text-anchor':'middle'},badge));
        }
        return group;
    }
    function short(text, limit) {
        return text.length <= limit ? text : text.slice(0,7) + '…' + text.slice(8-limit);
    }
    function vertex(n) {
        const group = interactive(n,'node ' + (n.tone || 'quiet'),n.name);
        group.setAttribute('transform',`translate(${n.x} ${n.y})`);
        const title = nodeTitle(n);
        const language = n.languages?.length ? ' · ' + n.languages[0] : '';
        const sub = n.files ? `Файлов ${n.files}${language}` : effects.get(n.kind) || nodeCaption(n);
        const tile = icon(n.kind === 'module' || n.kind === 'subsystem' ? 'module' : n.kind === 'file' ? 'file' : 'code');
        tile.setAttribute('x',19); tile.setAttribute('y',24);
        group.append(svg('rect',{width:W,height:H,rx:10,class:'card'}),
            svg('rect',{x:11,y:17,width:34,height:34,rx:9,class:'tile'}),tile,
            svg('text',{x:55,y:29},short(title,24)),svg('text',{x:55,y:48,class:'caption'},short(sub,20)));
        if (expandable(n)) {
            const open = branches.has(n.key);
            const label = (open ? 'Свернуть связи ' : 'Раскрыть связи ') + n.name;
            const toggle = svg('g',{class:'expand',transform:'translate(185 34)',role:'button',tabindex:0,
                'aria-label':label,'aria-expanded':open});
            toggle.append(svg('title',{},label),svg('circle',{r:13}),svg('path',{d:open ? 'M-6 0H6' : 'M-6 0H6M0 -6V6'}));
            toggle.onclick = e => {
                e.stopPropagation();
                inspect(n,group,true);
                expand(n,open ? 'collapse' : 'both');
            };
            toggle.onkeydown = e => {
                if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); toggle.onclick(e); }
            };
            group.append(toggle);
        }
        return group;
    }
    const map = $('map'), world = $('world');
    let bounds, zoom = 1, left = 0, top = 0, drag, manualLayout = false;
    function move() {
        world.setAttribute('transform',`translate(${left} ${top}) scale(${zoom})`);
        $('scale').textContent = Math.round(zoom*100)+'%';
    }
    function fit(overview = false) {
        if (!bounds || !model.nodes.length || !map.clientWidth || !map.clientHeight) return;
        const w = map.clientWidth, h = map.clientHeight;
        const whole = Math.min(1.25, Math.max(1,w-42)/bounds.width, Math.max(1,h-32)/bounds.height);
        zoom = overview || (activePath && !branches.size) ? whole : Math.max(.8,whole);
        const focus = [...groups].find(([,el]) => el===selected)?.[0] ||
            ($('layout').value === 'radial' ? model.nodes.reduce((a,b) => a.rows.length>=b.rows.length ? a : b)
                : model.nodes.find(n => n.tone==='source')) || model.nodes[0];
        const anchor = focus.from || focus;
        function offset(size, extent, centre) {
            const spare = size - extent*zoom;
            return spare >= 0 ? spare/2 : Math.max(spare-16, Math.min(16,size/2-centre*zoom));
        }
        left = offset(w,bounds.width,anchor.x+W/2);
        top = offset(h,bounds.height,anchor.y+H/2);
        move();
    }
    function draw(anchor) {
        const active = [...groups].find(([,el]) => el===selected)?.[0];
        const keyboard = world.contains(document.activeElement);
        groups.clear();
        world.classList.remove('tracing');
        if (!manualLayout && !anchor && !branches.size) {
            $('layout').value = activePath ? pathLayout(model.nodes.length,map.clientWidth,map.clientHeight) : 'layers';
        }
        bounds = layout(model,$('layout').value);
        world.replaceChildren(...model.links.map(edge), ...model.nodes.map(vertex));
        if (groups.has(active)) {
            selected = groups.get(active);
            selected.classList.add('selected');
        }
        for (const text of world.querySelectorAll('.node text')) {
            const limit = text.parentNode.querySelector('.expand') ? 110 : 137;
            if (text.getComputedTextLength() <= limit) continue;
            text.setAttribute('lengthAdjust','spacingAndGlyphs');
            text.setAttribute('textLength',limit);
        }
        const next = anchor && model.nodes.find(n => n.key === anchor.key);
        if (next) {
            left += (anchor.x-next.x)*zoom;
            top += (anchor.y-next.y)*zoom;
            move();
            inspect(next,groups.get(next),true);
            if (keyboard) selected.querySelector('.expand')?.focus({preventScroll:true});
            return;
        }
        fit();
    }
    function scale(factor, x=map.clientWidth/2, y=map.clientHeight/2) {
        const next = Math.min(4, Math.max(Math.min(.02,zoom), zoom*factor));
        left = x - (x-left) * next / zoom;
        top = y - (y-top) * next / zoom;
        zoom = next;
        move();
    }
    $('plus').onclick = () => scale(1.25);
    $('minus').onclick = () => scale(.8);
    $('layout').onchange = () => { manualLayout = true; draw(); };
    $('scale').onclick = () => scale(1/zoom);
    $('fit').onclick = () => fit(true);
    new ResizeObserver(() => {
        if (map.clientWidth && activePath && !manualLayout && !branches.size) draw();
        else fit();
    }).observe(map);
    map.onwheel = e => {
        e.preventDefault();
        const area = map.getBoundingClientRect();
        scale(e.deltaY < 0 ? 1.12 : 1/1.12, e.clientX-area.left, e.clientY-area.top);
    };
    map.onpointerdown = e => {
        if (e.target.closest('[role=button]')) return;
        map.setPointerCapture(e.pointerId);
        drag = [e.clientX-left, e.clientY-top];
    };
    map.onpointermove = e => {
        if (!drag) return;
        left = e.clientX-drag[0]; top = e.clientY-drag[1];
        move();
    };
    map.onlostpointercapture = () => { drag = null; };

    function status(message, ok) {
        $('status').textContent = message;
        $('status').classList.toggle('ready',ok);
    }
    let updateID = 0;
    function invalidate() {
        stale = true;
        branches.clear();
        $('more').disabled = true;
        status('Индекс обновлён',false);
        notice('Индекс изменился. Обновите запрос, чтобы раскрывать связи по актуальному коду.');
        display();
    }
    async function updateStatus() {
        const id = ++updateID;
        try {
            const {generation} = await api('info');
            if (id !== updateID) return;
            if (result && reportGeneration !== undefined && generation !== reportGeneration) {
                if (!stale) invalidate();
                return;
            }
            status(generation ? 'Индекс готов' : 'Индексация', !!generation);
        } catch { status('Нет связи',false); }
    }
    async function init() {
        try {
            info = await api('info');
            $('project').textContent = info.project;
            $('project').title = info.root;
            if (query.has('snapshot')) {
                const revision = $('snapshot-revision');
                revision.textContent = 'Снимок · ' + info.revision.slice(0,10);
                revision.title = info.revision;
                revision.hidden = false;
            }
            document.title = info.project + ' · CodeWaymark';
            $('version').textContent = 'CodeWaymark MCP ' + info.version;
            $('settings').disabled = false;
            for (const [name,[label,image]] of Object.entries(tools)) {
                if (name === 'audit_flows' && !info.manifest) continue;
                if (!info.tools.some(t => t.name === name)) continue;
                const button = element('button');
                const title = element('span',label);
                title.append(element('small',name));
                button.append(icon(image),title);
                button.dataset.tool = name;
                button.onclick = () => {
                    choose(name);
                    if (name === 'get_architecture') $('request').requestSubmit();
                    else phoneScroll($('panels'));
                };
                $('tools').append(button);
            }
            choose('get_architecture');
            await execute(argumentsFor($('request').elements));
            setInterval(updateStatus,8000);
        } catch (e) {
            status(query.has('snapshot') ? 'Снимок недоступен' : 'Нет связи',false);
            blank(e.message);
        }
    }
    init();
}
