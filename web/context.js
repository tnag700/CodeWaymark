'use strict';

const contextModes = {
    symbol:['Найти символ', 'Введите точное имя без пути. В записях выберите объявление для перехода к файлу или потоку. Снимите флажок «Список объявлений», чтобы увидеть код.', ['symbol']],
    task:['Найти по задаче', 'Введите ключевые слова из кода или документации. Получите фрагменты с путями и строками.', ['task']],
    file:['Изучить файл', 'Укажите путь от корня проекта. Граф покажет входящие и исходящие связи файла.', ['file']],
    method:['Разобрать метод', 'Введите имя функции или метода и выберите подсказку. Файл и строка объявления заполнятся автоматически.', ['symbol','file']],
    value:['Проследить значение', 'Выберите метод. Введите имя параметра или результата и укажите, куда идти по связям.', ['symbol','file','value','direction']]
};

function contextSpec(mode, structured = true) {
    const [, hint, required] = contextModes[mode];
    const fields = [...required];
    const ranked = mode === 'value' || (mode !== 'task' && structured);
    if (mode === 'value' || mode === 'method' && !ranked) fields.push('depth');
    if (mode !== 'task' && mode !== 'value') fields.push('structured');
    if (mode === 'method' || mode === 'value') fields.push('line');
    if (mode !== 'task' && (mode !== 'symbol' || ranked)) fields.push('include_tests');
    if (required.includes('file')) fields.push('include_inferred');
    if (mode === 'method' && !ranked) fields.push('semantic');
    fields.push(...ranked ? ['focus','page_size'] : ['wait_for_index'], 'budget_tokens');
    return {hint, required, fields};
}

function declaredMethod(row) {
    if (['function','method','constructor'].includes(row.kind)) return row.label;
    if (row.kind !== 'docs' && row.data?.reason) return row.data.symbol;
}

function contextTips(rows, field, file) {
    const unique = new Map();
    for (const row of rows) {
        const symbol = declaredMethod(row);
        if (!symbol || row.depth > 0 && row.data?.reason) continue;
        if (field === 'symbol' && file && file !== row.file) continue;
        const tip = field === 'file' ? {file:row.file} : {file:row.file,symbol,line:row.line};
        unique.set(JSON.stringify(tip), tip);
        if (unique.size === 5) break;
    }
    return [...unique.values()];
}

// Edges start at call sites. Only an indexed definition or a resolved target
// provides a declaration line suitable for overload selection.
function contextTarget({file, symbol, rows, declaration}) {
    if (symbol === '<module>') return {file};
    if (symbol && declaration) return {file,symbol,line:declaration};
    const owner = symbol && rows.find(row => row.file === file && row.data?.from === symbol && Number.isInteger(row.data.declaration));
    if (owner) return {file,symbol,line:owner.data.declaration};
    for (const row of rows) {
        const name = declaredMethod(row);
        if (row.file === file && name && (!symbol || name === symbol)) {
            return {file,symbol:name,line:row.line};
        }
        if (symbol && row.to?.file === file && (row.data?.to || row.to.symbol) === symbol) {
            if (row.terminal || row.data?.terminal) return {file};
            // A queue read or event subscription points inside the method.
            if (row.kind === 'queue' || row.kind === 'event' || !row.to.line) continue;
            if (['reads','writes','imports','references','implements','extends'].includes(row.data?.relation || row.kind)) return {file};
            return {file,symbol,line:row.to.line};
        }
    }
    return symbol && symbol !== '<module>' ? {file,symbol} : {file};
}

const coverageNames = {
    matched:'Подтверждено', partial:'Частично', none:'Без подтверждения',
    shifted:'Смещение строк', unverified:'Не проверено'
};
function coverageGroups(rows) {
    const counts = {};
    for (const {data} of rows) {
        if (data.coverage) counts[data.coverage] = (counts[data.coverage] || 0) + 1;
    }
    return counts;
}

function auditNotes(notes) {
    const prefix = 'Покрытие · ';
    const summary = notes.find(n => n.startsWith(prefix));
    if (!summary) return notes;
    const counts = JSON.parse(summary.slice(prefix.length));
    const labels = Object.entries(coverageNames).filter(([key]) => counts[key])
        .map(([key,label]) => label + ' ' + counts[key]);
    return ['Вся выборка · ' + (labels.join(' · ') || '0 шагов'), ...notes.filter(n => n !== summary)];
}

function driftDetails({drift, baseline}) {
    if (!drift) return '';
    const reasons = {
        moved:'Смещение строк', lost:'Подтверждение потеряно', weakened:'Подтверждение стало слабее',
        changed:'Подтверждение изменилось', missing_source:'Файл отсутствует', invalid_range:'Строки вне диапазона'
    };
    const previous = baseline ? ' · ранее на строке ' + baseline.line + ' · ' + baseline.evidence : '';
    return (reasons[drift] || drift) + previous;
}

if (typeof module !== 'undefined') module.exports = {contextSpec,contextTips,contextTarget,coverageGroups,coverageNames,auditNotes,driftDetails};
