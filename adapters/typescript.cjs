const fs = require('node:fs');
const { createHash } = require('node:crypto');
const path = require('node:path');
const readline = require('node:readline');

function typescript() {
  if (process.env.CODEWAYMARK_TYPESCRIPT) return require(process.env.CODEWAYMARK_TYPESCRIPT);
  try { return require('typescript'); }
  catch (error) {
    if (!process.env.APPDATA || error.code !== 'MODULE_NOT_FOUND') throw error;
    return require(path.join(process.env.APPDATA, 'npm/node_modules/typescript'));
  }
}
const ts = typescript();
// Resolve imports only against the supplied source set. Never load a target project's plugins.
const sources = new Map();
// noLib would otherwise make even an explicit Promise<T> an error type.
// Only mount declarations from CodeWaymark's own TypeScript installation.
const libraries = new Map();
for (const name of ['lib.es5.d.ts', 'lib.es2015.promise.d.ts']) {
  const file = path.join(path.dirname(ts.getDefaultLibFilePath({})), name);
  if (!fs.existsSync(file)) continue;
  const text = fs.readFileSync(file, 'utf8');
  libraries.set('/.codewaymark/' + name, {text, snapshot:ts.ScriptSnapshot.fromString(text)});
}
let revision = 0;
const snapshotHost = sources => ({
  getCompilationSettings: () => ({
    allowJs: true, checkJs: true, noLib: true, jsx: ts.JsxEmit.Preserve,
    target: ts.ScriptTarget.Latest, module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler
  }),
  getCurrentDirectory: () => '/',
  getDefaultLibFileName: () => '',
  getScriptFileNames: () => [...sources.keys(), ...libraries.keys()],
  getScriptVersion: file => String(sources.get(file)?.version),
  getScriptSnapshot: file => (sources.get(file) || libraries.get(file))?.snapshot,
  fileExists: file => sources.has(file) || libraries.has(file),
  readFile: file => (sources.get(file) || libraries.get(file))?.text
});
const host = snapshotHost(sources);
const service = ts.createLanguageService(host);

// Keep the immediate module edge even when a symbol resolves through a barrel.
function directImports(file, options) {
  const paths = new Set();
  for (const statement of file.statements) {
    if (!ts.isImportDeclaration(statement) && !ts.isExportDeclaration(statement)) continue;
    const spec = statement.moduleSpecifier;
    if (!spec || !ts.isStringLiteral(spec)) continue;
    const resolved = ts.resolveModuleName(spec.text, file.fileName, options, host).resolvedModule;
    if (resolved && sources.has(resolved.resolvedFileName)) paths.add(resolved.resolvedFileName.slice(1));
  }
  return paths;
}

function update({ files, changed, edited = changed, sources: snapshot }) {
  const names = new Set(files.map(f => '/' + f));
  const pending = new Set(edited);
  if (snapshot && files.some(f => (pending.has(f) || !sources.has('/' + f)) && !Object.hasOwn(snapshot, f)))
    return { error: 'missing_source' };
  for (const f of sources.keys()) if (!names.has(f)) sources.delete(f);
  for (const file of files) {
    const key = '/' + file;
    if (sources.has(key) && !pending.has(file)) continue;
    const text = snapshot ? snapshot[file] : fs.readFileSync(file, 'utf8');
    if (sources.get(key)?.text !== text)
      sources.set(key, { text, version: ++revision, snapshot: ts.ScriptSnapshot.fromString(text) });
  }
  const program = service.getProgram();
  const checker = program.getTypeChecker();
  const callableId = callableIds(checker);
  const facts = Object.create(null);
  const symbols = Object.create(null);
  const links = Object.create(null);
  const imports = Object.create(null);
  for (const file of changed) {
    if (!names.has('/' + file)) continue;
    symbols[file] = [];
    links[file] = [];
    const source = program.getSourceFile('/' + file);
    const dependencies = directImports(source, program.getCompilerOptions());
    facts[file] = analyze(source, checker, symbols[file], links[file], dependencies, callableId);
    imports[file] = [...dependencies].sort();
  }
  return { typed_version: 6, facts, symbols, links, imports };
}

function member(expr) {
  if (!expr) return;
  if (ts.isIdentifier(expr) || ts.isPrivateIdentifier(expr)) return expr.text;
  if (expr.kind === ts.SyntaxKind.ThisKeyword) return 'this';
  if (ts.isAwaitExpression(expr) || ts.isParenthesizedExpression(expr)) return member(expr.expression);
  if (ts.isPropertyAccessExpression(expr)) return [member(expr.expression), member(expr.name)].filter(Boolean).join('.');
}

function recipient(node) {
  while (ts.isAwaitExpression(node.parent) || ts.isParenthesizedExpression(node.parent)) node = node.parent;
  const p = node.parent;
  if (ts.isVariableDeclaration(p)) return member(p.name);
  if (ts.isReturnStatement(p)) return 'return';
  if (ts.isBinaryExpression(p) && p.operatorToken.kind === ts.SyntaxKind.EqualsToken) return member(p.left);
}

function line(node) {
  return node.getSourceFile().getLineAndCharacterOfPosition(node.getStart()).line + 1;
}

function functionName(node) {
  return member(node.name) || member(node.parent.name);
}

function unwrap(expr) {
  while (expr && ts.isParenthesizedExpression(expr)) expr = expr.expression;
  return expr;
}

function baseOf(expr) {
  while (ts.isPropertyAccessExpression(expr) && !expr.questionDotToken) expr = expr.expression;
  if (ts.isIdentifier(expr) || expr.kind === ts.SyntaxKind.ThisKeyword) return expr;
}

function declaration(id, owner, checker) {
  const symbol = checker.getSymbolAtLocation(id);
  const local = symbol?.valueDeclaration;
  if (!local?.name || symbol.declarations?.length !== 1 || ts.findAncestor(local, ts.isFunctionLike) !== owner ||
      !ts.isIdentifier(local.name) || local.end >= id.pos) return;
  if (ts.isVariableDeclaration(local)) {
    // Hoisted var declarations may have skipped their initialization. Avoid shadowed names, too.
    const statement = local.parent.parent;
    const block = statement.parent;
    if (!ts.isVariableStatement(statement) || !ts.isBlock(block) || block.end < id.end ||
        (block !== owner.body && checker.resolveName(id.text, block.parent, ts.SymbolFlags.Value, false))) return;
  }
  return local;
}

function derivations(local, owner, checker, writes) {
  const chain = [];
  while (local.initializer && chain.length < 6) {
    let source = unwrap(local.initializer);
    let operation = 'copy';
    if (ts.isBinaryExpression(source)) {
      operation = ts.tokenToString(source.operatorToken.kind);
      if (!['+', '-', '*', '/', '%'].includes(operation)) break;
      const literal = node => ts.isNumericLiteral(node) || ts.isStringLiteralLike(node);
      if (literal(source.right)) source = unwrap(source.left);
      else if (literal(source.left)) source = unwrap(source.right);
      else break;
    } else if (ts.isAsExpression(source) || ts.isTypeAssertionExpression(source)) {
      operation = 'cast';
      source = unwrap(source.expression);
    } else if (ts.isAwaitExpression(source)) {
      operation = 'await';
      source = unwrap(source.expression);
    }
    const root = baseOf(source);
    if (!root) break;
    const step = { input: member(source), output: local.name.text, operation, line: line(local) };
    let previous;
    if (ts.isIdentifier(root)) {
      const value = declaration(root, owner, checker);
      if (!value || writes.has(root.text)) break;
      if (ts.isParameter(value)) {
        if (source === root) step.forwarded = true;
      } else if (ts.isVariableDeclaration(value)) {
        if (source === root) previous = value;
      } else break;
    }
    chain.unshift(step);
    if (!previous) break;
    local = previous;
  }
  return chain.length ? chain : undefined;
}

// Include assignments in closures, even when the closure is declared after the use.
function writtenNames(owner, writes) {
  if (!writes.has(owner)) {
    const names = new Set();
    function collect(node) {
      if (ts.isIdentifier(node) && ts.isAssignmentTarget(node)) names.add(node.text);
      ts.forEachChild(node, collect);
    }
    collect(owner);
    writes.set(owner, names);
  }
  return writes.get(owner);
}

function bind(arg, parameter, checker, writes) {
  const binding = { input: member(arg), parameter };
  if (!ts.isIdentifier(arg)) return binding;
  const owner = ts.findAncestor(arg, ts.isFunctionLike);
  if (!owner || !functionName(owner)) return binding;
  const local = declaration(arg, owner, checker);
  if (!local || writtenNames(owner, writes).has(arg.text)) return binding;
  if (ts.isParameter(local)) binding.forwarded = true;
  if (ts.isVariableDeclaration(local) && local.initializer) {
    let init = local.initializer;
    while (ts.isAwaitExpression(init) || ts.isParenthesizedExpression(init)) init = init.expression;
    if (ts.isCallExpression(init)) binding.source_line = line(init);
    else binding.derivations = derivations(local, owner, checker, writes.get(owner));
  }
  return binding;
}

function callConsumers(file, checker, writes) {
  const consumers = new Map();
  function record(expr, guard) {
    expr = unwrap(expr);
    if (ts.isIdentifier(expr)) {
      const owner = ts.findAncestor(expr, ts.isFunctionLike);
      const local = owner && declaration(expr, owner, checker);
      if (!local || !ts.isVariableDeclaration(local) || !local.initializer ||
          writtenNames(owner, writes).has(expr.text)) return;
      expr = unwrap(local.initializer);
    }
    if (ts.isAwaitExpression(expr)) expr = unwrap(expr.expression);
    if (ts.isCallExpression(expr) && !consumers.has(expr))
      consumers.set(expr, { consumer_kind: ts.isIfStatement(guard) ? 'if' : 'switch', consumer_line: line(guard) });
  }
  function visit(node) {
    if (ts.isSwitchStatement(node)) record(node.expression, node);
    if (ts.isIfStatement(node)) {
      const test = unwrap(node.expression);
      if (ts.isPrefixUnaryExpression(test) && test.operator === ts.SyntaxKind.ExclamationToken)
        record(test.operand, node);
      else if (ts.isBinaryExpression(test) && ['==', '===', '!=', '!==', '<', '>', '<=', '>=']
        .includes(ts.tokenToString(test.operatorToken.kind))) {
        record(test.left, node);
        record(test.right, node);
      } else record(test, node);
    }
    ts.forEachChild(node, visit);
  }
  visit(file);
  return consumers;
}

function returnType(type, checker) {
  // Literal types can occur inside inferred generics and object shapes.
  const name = checker.typeToString(checker.getBaseTypeOfLiteralType(type));
  return /^[\p{ID_Continue}$., <>|&\[\]]+$/u.test(name) ? name : undefined;
}

function literalConstant(id, checker) {
  let symbol = checker.getSymbolAtLocation(id);
  if (symbol?.flags & ts.SymbolFlags.Alias) symbol = checker.getAliasedSymbol(symbol);
  const decl = symbol?.valueDeclaration;
  if (!decl || symbol.declarations?.length !== 1 || !ts.isVariableDeclaration(decl) ||
      !ts.isIdentifier(decl.name) || !decl.initializer || !(decl.parent.flags & ts.NodeFlags.Const) ||
      !sources.has(decl.getSourceFile().fileName)) return;
  const init = unwrap(decl.initializer);
  let constant, value_type;
  if (ts.isStringLiteralLike(init)) {
    constant = '<string>';
    value_type = 'string';
  } else if (init.kind === ts.SyntaxKind.TrueKeyword || init.kind === ts.SyntaxKind.FalseKeyword) {
    constant = String(init.kind === ts.SyntaxKind.TrueKeyword);
    value_type = 'boolean';
  } else {
    const signed = ts.isPrefixUnaryExpression(init) &&
      [ts.SyntaxKind.PlusToken, ts.SyntaxKind.MinusToken].includes(init.operator);
    const number = signed ? init.operand : init;
    if (!ts.isNumericLiteral(number) || !Number.isSafeInteger(Number(number.text))) return;
    constant = String(Number(number.text) * (signed && init.operator === ts.SyntaxKind.MinusToken ? -1 : 1));
    value_type = 'number';
  }
  return { decl, data: { constant, value_type, span: [id.getStart(), id.end] } };
}

function parameters(call, decl) {
  if (!decl?.parameters || !call.arguments.length) return;
  const result = new Array(call.arguments.length).fill('');
  const offset = member(decl.parameters[0]?.name) === 'this' ? 1 : 0;
  for (const [i, arg] of call.arguments.entries()) {
    const param = decl.parameters[i + offset];
    if (!param || param.dotDotDotToken || ts.isSpreadElement(arg)) break;
    if (ts.isIdentifier(param.name)) result[i] = param.name.text;
  }
  return result;
}

function declarationKind(node) {
  if (ts.isClassLike(node)) return 'class';
  if (ts.isInterfaceDeclaration(node)) return 'interface';
  if (ts.isModuleDeclaration(node)) return 'namespace';
  if (ts.isTypeAliasDeclaration(node)) return 'type';
  if (ts.isEnumDeclaration(node)) return 'enum';
  if (ts.isConstructorDeclaration(node)) return 'constructor';
  if (ts.isMethodDeclaration(node) || ts.isMethodSignature(node)) return 'method';
  if (ts.isFunctionDeclaration(node) || ts.isFunctionExpression(node) || ts.isArrowFunction(node))
    return ts.isPropertyDeclaration(node.parent) ? 'method' : 'function';
  if (ts.isPropertyDeclaration(node) || ts.isPropertySignature(node)) {
    if (!node.initializer || !ts.isFunctionLike(node.initializer)) return 'field';
  }
}

function declaredName(node) {
  if (ts.isConstructorDeclaration(node)) return 'constructor';
  return ts.isFunctionLike(node) ? functionName(node) : member(node.name);
}

function qualified(node) {
  const names = [];
  for (let n = node; n; n = n.parent) {
    if (!declarationKind(n)) continue;
    const name = declaredName(n);
    if (name) names.push(name);
  }
  return names.reverse().join('::');
}

function callableIds(checker) {
  const ids = new Map(), ordinals = new Map();
  return declaration => {
    if (!declaration || !ts.isFunctionLike(declaration)) return;
    if (ids.has(declaration)) return ids.get(declaration);
    const file = declaration.getSourceFile();
    if (!ordinals.has(declaration)) {
      // Shadowed functions may have identical qualified names and signatures.
      // Declaration order survives edits to whitespace and line endings.
      let next = 0;
      function visit(node) {
        if (ts.isFunctionLike(node)) ordinals.set(node, ++next);
        ts.forEachChild(node, visit);
      }
      visit(file);
    }
    const signature = checker.getSignatureFromDeclaration(declaration);
    if (!signature || !ordinals.has(declaration)) return;
    // Hash the uninstantiated signature. Types may contain private literals.
    const digest = createHash('sha256')
      .update(checker.signatureToString(signature, declaration, ts.TypeFormatFlags.NoTruncation))
      .digest('hex');
    const id = [file.fileName.slice(1), qualified(declaration), ordinals.get(declaration), digest].join('#');
    ids.set(declaration, id);
    return id;
  };
}

function overloadBody(decl, checker) {
  if (!decl?.name || decl.body || decl.getSourceFile().isDeclarationFile ||
      !(ts.isFunctionDeclaration(decl) || ts.isMethodDeclaration(decl))) return;
  const parts = checker.getSymbolAtLocation(decl.name)?.declarations;
  const bodies = parts?.filter(d => d.kind === decl.kind && d.body);
  if (bodies?.length !== 1 || bodies[0].parent !== decl.parent || !checker.isImplementationOfOverload(bodies[0])) return;
  const body = bodies[0];
  if (body.parameters.every(p => ts.isIdentifier(p.name) && !p.dotDotDotToken && p.name.text !== 'this'))
    return body;
}

function analyze(file, checker, symbols, links, dependencies, callableId) {
  const result = [];
  const writes = new Map();
  const consumers = callConsumers(file, checker, writes);
  function visit(node, owner, scope) {
    if (ts.isFunctionLike(node)) owner = functionName(node) || '<anonymous>';
    const kind = declarationKind(node);
    const name = kind && declaredName(node);
    if (name) {
      scope = scope ? scope + '::' + name : name;
      const signature = node.parameters?.every(p => ts.isIdentifier(p.name))
        ? '(' + node.parameters.map(p => p.name.text).join(', ') + ')' : undefined;
      symbols.push({ name: scope, kind, line: line(node), symbol_id: callableId(node),
        end: file.getLineAndCharacterOfPosition(node.end).line + 1, signature });
    }

    function connect(kind, ref) {
      let symbol = checker.getSymbolAtLocation(ref);
      if (symbol?.flags & ts.SymbolFlags.Alias) symbol = checker.getAliasedSymbol(symbol);
      let target = symbol?.valueDeclaration || symbol?.declarations?.[0];
      if (target && libraries.has(target.getSourceFile().fileName)) return;
      if (target && ts.isVariableDeclaration(target) && target.initializer && ts.isFunctionLike(target.initializer))
        target = target.initializer;
      if (!target || !declarationKind(target) || !declaredName(target)) return;
      links.push({ owner: scope || '<module>', kind, line: line(node), name: qualified(target),
        target_file: target.getSourceFile().fileName.slice(1), target_line: line(target) });
    }
    // Ambient types can cross files without a module import.
    if (ts.isTypeReferenceNode(node)) {
      const symbol = checker.getSymbolAtLocation(node.typeName);
      for (const decl of symbol?.declarations || []) {
        const path = decl.getSourceFile().fileName;
        if (path !== file.fileName && sources.has(path)) dependencies.add(path.slice(1));
      }
    }
    if (ts.isExpressionWithTypeArguments(node) && ts.isHeritageClause(node.parent))
      connect(node.parent.token === ts.SyntaxKind.ImplementsKeyword ? 'implements' : 'extends', node.expression);
    // A compatible shape alone is not an explicit implementation. Bind the
    // individual member as well as the class, rejecting overload groups.
    if (ts.isMethodDeclaration(node) && node.body && ts.isClassLike(node.parent) &&
        ts.isIdentifier(node.name) && checker.getSymbolAtLocation(node.name)?.declarations?.length === 1 &&
        !node.modifiers?.some(m => m.kind === ts.SyntaxKind.StaticKeyword)) {
      for (const clause of node.parent.heritageClauses || []) {
        if (clause.token !== ts.SyntaxKind.ImplementsKeyword) continue;
        const instance = checker.getTypeAtLocation(node.parent);
        for (const type of clause.types) {
          const contract = checker.getTypeAtLocation(type);
          const decls = contract.getProperty(node.name.text)?.declarations;
          if (decls?.length !== 1 || !ts.isMethodSignature(decls[0]) ||
              !checker.isTypeAssignableTo(instance, contract)) continue;
          const target = decls[0], targetFile = target.getSourceFile().fileName;
          if (!sources.has(targetFile)) continue;
          if (targetFile !== file.fileName) dependencies.add(targetFile.slice(1));
          links.push({owner:scope,kind:'implements',line:line(node),name:qualified(target),
            target_file:targetFile.slice(1),target_line:line(target)});
        }
      }
    }
    if (ts.isNewExpression(node)) connect('instantiates', node.expression);
    if (ts.isImportSpecifier(node) || (ts.isImportClause(node) && node.name)) connect('imports', node.name);
    function add(kind, name, decl, extra) {
      const fact = { owner, kind, name, line: line(node), ...extra };
      if (decl && !libraries.has(decl.getSourceFile().fileName)) {
        fact.target_file = decl.getSourceFile().fileName.slice(1);
        fact.target_line = line(decl);
      }
      result.push(fact);
    }
    if (ts.isCallExpression(node)) {
      const signature = checker.getResolvedSignature(node);
      // Recovery and union signatures can carry an arbitrary first declaration.
      const declaration = (signature?.flags & ts.SignatureFlags.IsSignatureCandidateForOverloadFailure) ||
        signature?.compositeSignatures?.some(part => part.declaration !== signature.declaration)
        ? undefined : signature?.declaration;
      const decl = declaration && !libraries.has(declaration.getSourceFile().fileName) ? declaration : undefined;
      const name = member(node.expression);
      if (name) {
        const returnValue = declaration && checker.getReturnTypeOfSignature(signature);
        const returned = returnValue?.symbol;
        const promise = (returned?.name === 'Promise' || returned?.name === 'PromiseLike') &&
          returned.declarations?.every(d => libraries.has(d.getSourceFile().fileName));
        const method = member(decl?.name);
        const type = member(decl?.parent.name);
        const arrow = decl && ts.isArrowFunction(decl) && ts.isVariableDeclaration(decl.parent);
        const qualified = method && type ? type + '.' + method : method || (arrow && type) || name;
        const args = node.arguments.map(member).filter(Boolean).join(', ');
        const slots = parameters(node, declaration);
        const bindings = decl && slots?.flatMap((slot, i) => slot && baseOf(node.arguments[i])
          ? [bind(node.arguments[i], slot, checker, writes)] : []);
        const sinks = !decl && node.arguments.flatMap((arg, i) =>
          baseOf(arg) ? [bind(arg, '#' + (i + 1), checker, writes)] : []);
        const span = node.getLastToken(file)?.kind === ts.SyntaxKind.CloseParenToken &&
          !(node.flags & ts.NodeFlags.ThisNodeHasError) ? [node.getStart(file), node.end] : undefined;
        const expr = unwrap(node.expression);
        const id = ts.isPropertyAccessExpression(expr) ? expr.name : expr;
        add(declaration ? 'call' : 'unknown_call', qualified, decl, {
          span, name_span: span && (ts.isIdentifier(id) || ts.isPrivateIdentifier(id))
            ? [id.getStart(file), id.end] : undefined,
          value_type: decl ? returnType(returnValue, checker) : undefined,
          ...decl && consumers.get(node),
          symbol_id: callableId(declaration), implementation_id: callableId(overloadBody(decl, checker)),
          argument_parameters: slots,
          typed: promise ? {kind:'promise', end:node.end} : undefined,
          arguments: args || undefined, result: recipient(node), bindings: bindings?.length ? bindings : undefined,
          sinks: sinks.length ? sinks : undefined
        });
        if (/\.(emit|on|off|dispatchEvent|addEventListener|removeEventListener)$/.test(name)) add('event', name);
        if (/^(localStorage|sessionStorage)\.(setItem|getItem|removeItem|clear)$/.test(name)) add('storage', name);
      }
    } else if (ts.isPropertyAccessExpression(node) && !(ts.isCallExpression(node.parent) && node.parent.expression === node)) {
      const decl = checker.getSymbolAtLocation(node.name)?.valueDeclaration;
      const p = node.parent;
      const write = (ts.isBinaryExpression(p) && p.left === node &&
        p.operatorToken.kind >= ts.SyntaxKind.FirstAssignment && p.operatorToken.kind <= ts.SyntaxKind.LastAssignment)
        || ((ts.isPrefixUnaryExpression(p) || ts.isPostfixUnaryExpression(p)) &&
            (p.operator === ts.SyntaxKind.PlusPlusToken || p.operator === ts.SyntaxKind.MinusMinusToken));
      const assigned = write && ts.isBinaryExpression(p) &&
        p.operatorToken.kind === ts.SyntaxKind.EqualsToken && baseOf(p.right);
      const literal = !write && literalConstant(node.name, checker);
      const read = !write && decl && sources.has(decl.getSourceFile().fileName)
        ? { span: [node.name.getStart(file), node.name.end], value_type: returnType(checker.getTypeAtLocation(node), checker) }
        : undefined;
      add(write ? 'write' : 'read', member(node), literal?.decl || decl,
        assigned ? { bindings: [bind(p.right, 'write', checker, writes)] } : literal?.data || read);
    } else if (ts.isIdentifier(node) && ts.isInExpressionContext(node) && !ts.isAssignmentTarget(node) &&
               !(ts.isPropertyAccessExpression(node.parent) && node.parent.name === node)) {
      const literal = literalConstant(node, checker);
      if (literal) add('read', node.text, literal.decl, literal.data);
    } else if (ts.isIfStatement(node) || ts.isSwitchStatement(node) || ts.isConditionalExpression(node)) {
      add('guard', ts.isIfStatement(node) ? 'if' : ts.isSwitchStatement(node) ? 'switch' : '?:');
    } else if (ts.isThrowStatement(node) || ts.isCatchClause(node)) {
      const thrown = ts.isThrowStatement(node) && unwrap(node.expression);
      const detail = thrown && ts.isNewExpression(thrown) && baseOf(thrown.expression)
        ? member(thrown.expression).split('.').pop() : undefined;
      add('error', ts.isThrowStatement(node) ? 'throw' : 'catch', undefined, { detail });
    } else if (ts.isReturnStatement(node)) {
      const expr = unwrap(node.expression);
      const detail = expr && baseOf(expr) ? member(expr) : undefined;
      const binding = expr && ts.isIdentifier(expr) && bind(expr, 'return', checker, writes);
      add('return', member(expr) || 'return', undefined, {
        detail, bindings: binding?.derivations || binding?.forwarded || binding?.source_line ? [binding] : undefined
      });
    }
    ts.forEachChild(node, child => visit(child, owner, scope));
  }
  visit(file, '<module>', '');
  return result;
}

// A configured view is isolated from the long-lived, project-wide card service.
// Both the compiler and config parser see only snapshots supplied by CodeWaymark.
function configured({configuration, documents, file, symbol, line}) {
  const sources = new Map();
  const host = snapshotHost(sources);
  for (const [name,text] of Object.entries(documents)) {
    sources.set('/'+name,{text, version:1, snapshot:ts.ScriptSnapshot.fromString(text)});
  }
  const config = '/'+configuration;
  const dir = path.posix.dirname(config);
  const parsed = ts.parseConfigFileTextToJson(config, host.readFile(config));
  if (parsed.error) return {error:'invalid_config',code:parsed.error.code};
  const tree = new Map();
  for (const name of sources.keys()) {
    let parent = '/';
    const parts = name.slice(1).split('/');
    for (const [i,part] of parts.entries()) {
      if (!tree.has(parent)) tree.set(parent,{files:[],directories:new Set()});
      const folder = tree.get(parent);
      if (i===parts.length-1) folder.files.push(part);
      else folder.directories.add(part);
      parent=path.posix.join(parent,part);
    }
  }
  const readDirectory = (root,ext,exclude,include,depth) => ts.matchFiles(root,ext,exclude,include,true,'/',depth,p=>{
    const folder=tree.get(path.posix.resolve('/',p));
    return {files:folder?.files || [], directories:[...(folder?.directories || [])]};
  }, p=>p);
  const opts=ts.parseJsonConfigFileContent(parsed.config,{...host, useCaseSensitiveFileNames:true,readDirectory},dir,{},config);
  if (opts.errors.length) return {error:'config_diagnostics',code:opts.errors[0].code};
  const roots=new Set(opts.fileNames);
  const ls=ts.createLanguageService({...host, getScriptFileNames:()=>[...roots,...libraries.keys()],
    getCompilationSettings:()=>({...opts.options,noLib:true,noEmit:true,types:[],plugins:[]})});
  const program=ls.getProgram();
  const result={version:ts.version,membership:Object.create(null),calls:[],unresolved:0,
    missing:[...roots].filter(f=>!sources.has(f)).length,references:opts.projectReferences?.length || 0};
  for (const name of sources.keys()) {
    if (name.endsWith('.json')) continue;
    const source=program.getSourceFile(name);
    result.membership[name.slice(1)] = roots.has(name)?'root':source?'imported':'outside';
    if (source) for (const stmt of source.statements) {
      if ((ts.isImportDeclaration(stmt) || ts.isExportDeclaration(stmt)) && stmt.moduleSpecifier &&
          !program.getTypeChecker().getSymbolAtLocation(stmt.moduleSpecifier)) result.unresolved++;
    }
  }
  if (!symbol) return result;
  const src=program.getSourceFile('/'+file);
  if (!src) return {...result,status:'outside'};
  const matches=[];
  function visit(n) {
    if (ts.isFunctionLike(n) && n.name && n.name.getText(src)===symbol &&
        (!line || src.getLineAndCharacterOfPosition(n.name.getStart(src)).line+1===line)) matches.push(n.name.getStart(src));
    ts.forEachChild(n,visit);
  }
  visit(src);
  if (matches.length!==1) return {...result,status:matches.length?'ambiguous':'unresolved'};
  const pos=matches[0];
  const prepared=ls.prepareCallHierarchy(src.fileName,pos);
  const items=Array.isArray(prepared)?prepared:[prepared];
  if (items.length!==1 || items[0]?.file!==src.fileName || items[0]?.selectionSpan.start!==pos)
    return {...result,status:'unresolved'};
  const locate=(sf,index)=>sf.getLineAndCharacterOfPosition(index).line+1;
  for (const incoming of [true,false]) {
    const calls=incoming?ls.provideCallHierarchyIncomingCalls(src.fileName,pos):ls.provideCallHierarchyOutgoingCalls(src.fileName,pos);
    for (const call of calls) {
      const other=incoming?call.from:call.to;
      if (!sources.has(other.file)) continue;
      const caller=incoming?program.getSourceFile(other.file):src;
      for (const site of call.fromSpans) {
        result.calls.push({kind:incoming?'caller':'call',name:other.name,file:caller.fileName.slice(1),
          line:locate(caller,site.start),column:caller.getLineAndCharacterOfPosition(site.start).character,
          to:incoming?file:other.file.slice(1),definition:incoming?locate(src,pos):locate(program.getSourceFile(other.file),other.selectionSpan.start)});
      }
    }
  }
  result.status=result.calls.length?'found':'empty';
  return result;
}

const input = readline.createInterface({ input: process.stdin });
input.on('line', line => {
  const request = JSON.parse(line);
  process.stdout.write(JSON.stringify(request.configuration ? configured(request) : update(request)) + '\n');
});
