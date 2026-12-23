using System.Text;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Serialization;
using Microsoft.AspNetCore.Razor.Language;
using Microsoft.AspNetCore.Razor.Language.Intermediate;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Operations;
using Microsoft.CodeAnalysis.Text;

Console.InputEncoding = Console.OutputEncoding = new UTF8Encoding(false);
var json = new JsonSerializerOptions { DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull };
using var output = Console.OpenStandardOutput();
void Reply<T>(T message)
{
    JsonSerializer.Serialize(output, message, json);
    output.Write("\n"u8);
    output.Flush();
}

// Never evaluate a target project's build, source generators, analyzers or scripts.
var runtime = ((string)AppContext.GetData("TRUSTED_PLATFORM_ASSEMBLIES")!).Split(Path.PathSeparator);
var compilation = CSharpCompilation.Create("CodeWaymark",
    references: runtime.Select(path => MetadataReference.CreateFromFile(path)),
    syntaxTrees: [CSharpSyntaxTree.ParseText("""
        global using System;
        global using System.Collections.Generic;
        global using System.IO;
        global using System.Linq;
        global using System.Threading;
        global using System.Threading.Tasks;
        """)]);
var trees = new Dictionary<string, SyntaxTree>();
var maps = new Dictionary<string, SourceMap>();
var components = new Dictionary<string, string>();
var codeBehind = new Dictionary<string, (string Namespace, bool Partial)>();
var paired = new Dictionary<string, string>();
var webReferences = new Lazy<PortableExecutableReference[]>(WebReferences);
var webImports = SyntaxFactory.ParseCompilationUnit("using Microsoft.AspNetCore.Builder;using Microsoft.AspNetCore.Http;using Microsoft.Extensions.DependencyInjection;").Usings.ToArray();
var workers = Math.Min(8, Environment.ProcessorCount);
var graphs = new MethodGraph(CallableId);
while (Console.ReadLine() is { } line)
{
    Batch request;
    try
    {
        using var message = JsonDocument.Parse(line);
        if (message.RootElement.ValueKind != JsonValueKind.Object) throw new JsonException();
        if (message.RootElement.TryGetProperty("op", out _))
        {
            Reply(graphs.Query(message.RootElement, compilation, trees, maps));
            continue;
        }
        request = message.RootElement.Deserialize<Batch>()!;
        if (request is not { files: not null, changed: not null } ||
            request.files.Any(string.IsNullOrEmpty) || request.changed.Any(string.IsNullOrEmpty) ||
            request.edited?.Any(string.IsNullOrEmpty) == true ||
            request.sources?.Values.Any(value => value == null) == true)
            throw new JsonException();
    }
    catch (JsonException)
    {
        // A bad line still consumes exactly one response. The peer must
        // discard an unkeyed failure rather than attributing it to a method.
        Reply(new { status = "semantic_gap", reason = "bad_request" });
        continue;
    }
    var pending = request.files.Except(trees.Keys).Union((request.edited ?? request.changed).Intersect(request.files)).ToHashSet();
    if (request.sources is { } sources && pending.Any(file => !sources.ContainsKey(file)))
    {
        Reply(new { error = "missing_source" });
        continue;
    }
    // Rust snapshots include the UTF-8 BOM as one UTF-16 code unit. Preserve it for direct reads too.
    string Read(string file) => request.sources == null ? Encoding.UTF8.GetString(File.ReadAllBytes(file)) : request.sources[file];
    var removedFiles = trees.Keys.Except(request.files).ToArray();
    foreach (var removed in removedFiles)
    {
        compilation = compilation.RemoveSyntaxTrees(trees[removed]);
        trees.Remove(removed);
        maps.Remove(removed);
        components.Remove(removed);
    }
    foreach (var file in pending.Where(f => f.EndsWith(".razor", StringComparison.OrdinalIgnoreCase)))
        components[file] = Read(file);
    foreach (var imports in pending.Concat(removedFiles).Where(IsImports).ToArray())
        pending.UnionWith(components.Keys.Where(file => InScope(file, imports)));
    // Code-behind determines the projected class. Parse its snapshot once, before
    // projecting markup, including when only the C# file changed.
    var prepared = pending.Where(IsCodeBehind).ToDictionary(file => file,
        file => CSharpSyntaxTree.ParseText(Read(file), path: file));
    if (prepared.Count > 0 || removedFiles.Any(IsCodeBehind))
    {
        foreach (var file in removedFiles.Where(IsCodeBehind)) codeBehind.Remove(file[..^3]);
        foreach (var (file, tree) in prepared)
        {
            if (ComponentClass(tree) is { } type) codeBehind[file[..^3]] = type;
            else codeBehind.Remove(file[..^3]);
        }
        // Projects share a compilation. Never join components with colliding full names.
        var unique = codeBehind.GroupBy(p => (Path.GetFileNameWithoutExtension(p.Key), p.Value.Namespace.Replace("@", "")))
            .Where(g => g.Count() == 1).Select(g => g.Single()).Where(p => p.Value.Partial)
            .ToDictionary(p => p.Key, p => p.Value.Namespace);
        foreach (var path in paired.Keys.Union(unique.Keys))
            if (components.ContainsKey(path) && paired.GetValueOrDefault(path) != unique.GetValueOrDefault(path))
                pending.Add(path);
        paired = unique;
    }
    var additions = new List<SyntaxTree>();
    var edits = pending.AsParallel().AsOrdered().WithDegreeOfParallelism(workers).Select(file =>
    {
        var map = new SourceMap();
        prepared.TryGetValue(file, out var parsed);
        var text = components.TryGetValue(file, out var razor)
            ? ComponentSource(file, razor, components, map, paired.GetValueOrDefault(file))
            : parsed?.GetText().ToString() ?? Read(file);
        trees.TryGetValue(file, out var previous);
        var tree = previous?.GetText().ToString() == text ? null : parsed ?? CSharpSyntaxTree.ParseText(text, path: file);
        if (tree != null && (text.Contains("WebApplication") || text.Contains("HttpContext")) &&
            tree.GetRoot().DescendantNodes().OfType<IdentifierNameSyntax>().Any(id =>
                id.Identifier.ValueText is "WebApplication" or "HttpContext" or "WebApplicationBuilder") &&
            webReferences.Value.Length != 0)
        {
            // Keep web SDK imports file-scoped and preserve all physical line numbers.
            tree = tree.WithRootAndOptions(tree.GetCompilationUnitRoot().AddUsings(webImports), tree.Options);
            map.WebWidth = tree.Length - text.Length;
        }
        return (file, previous, tree, map);
    }).ToArray();
    if (webReferences.IsValueCreated && webReferences.Value.Length > 0 &&
        !compilation.References.Contains(webReferences.Value[0]))
        compilation = compilation.AddReferences(webReferences.Value);
    foreach (var (file, previous, tree, map) in edits)
    {
        maps[file] = map;
        if (tree == null) continue;
        trees[file] = tree;
        if (previous == null) additions.Add(tree);
        else compilation = compilation.ReplaceSyntaxTree(previous, tree);
    }
    if (additions.Count != 0) compilation = compilation.AddSyntaxTrees(additions);
    var changed = request.changed.Where(trees.ContainsKey).AsParallel().WithDegreeOfParallelism(workers)
        .ToDictionary(file => file, file =>
        {
            var symbols = new List<Declaration>();
            var links = new List<Link>();
            var facts = Analyze(compilation.GetSemanticModel(trees[file]), symbols, links, maps[file]).ToArray();
            var (shape, layout) = Shape(trees[file], maps[file]);
            return (facts, symbols, links, shape, layout);
        });
    Reply(new {
        typed_version = 6,
        callback_version = 1,
        capabilities = new { method_cfg = 1 },
        facts = changed.ToDictionary(p => p.Key, p => p.Value.facts),
        symbols = changed.ToDictionary(p => p.Key, p => p.Value.symbols),
        links = changed.ToDictionary(p => p.Key, p => p.Value.links),
        shapes = changed.ToDictionary(p => p.Key, p => p.Value.shape),
        layouts = changed.ToDictionary(p => p.Key, p => p.Value.layout)
    });
}

int Line(Location location, bool end = false)
{
    var span = location.GetLineSpan();
    var line = end ? span.EndLinePosition.Line : span.StartLinePosition.Line;
    return maps.TryGetValue(location.SourceTree!.FilePath, out var map) ? map.Line(line) : line + 1;
}

static (string shape, string layout) Shape(SyntaxTree tree, SourceMap map)
{
    // Keep declaration identity independent of physical lines. Include token
    // positions even for tuple elements without a separate declaration.
    var tokens = tree.GetRoot().DescendantTokens(node => node is not (BlockSyntax or ArrowExpressionClauseSyntax));
    var lines = tree.GetText().Lines;
    var text = new StringBuilder();
    var positions = new StringBuilder();
    foreach (var token in tokens)
    {
        text.Append(token.Text.Length).Append(':').Append(token.Text);
        positions.Append(map.Line(lines.IndexOf(token.SpanStart))).Append(':');
    }
    static string Digest(StringBuilder value) =>
        Convert.ToHexStringLower(SHA256.HashData(Encoding.UTF8.GetBytes(value.ToString())));
    return (Digest(text), Digest(positions));
}

// Only inspect metadata from the local .NET host. Never search the target workspace for assemblies.
static PortableExecutableReference[] WebReferences()
{
    var runtime = new DirectoryInfo(System.Runtime.InteropServices.RuntimeEnvironment.GetRuntimeDirectory());
    if (runtime.Parent?.Parent is not { } shared) return [];
    var web = Path.Combine(shared.FullName, "Microsoft.AspNetCore.App");
    if (!Directory.Exists(web)) return [];
    var path = Directory.EnumerateDirectories(web, $"{Environment.Version.Major}.{Environment.Version.Minor}.*")
        .OrderByDescending(p => Version.TryParse(Path.GetFileName(p), out var v) ? v : null).FirstOrDefault();
    if (path == null) return [];
    return Directory.EnumerateFiles(path, "Microsoft.*.dll").Select(p => MetadataReference.CreateFromFile(p)).ToArray();
}

static bool IsImports(string path) => Path.GetFileName(path).Equals("_Imports.razor", StringComparison.OrdinalIgnoreCase);
static bool InScope(string file, string imports) =>
    file.StartsWith(imports[..^"_Imports.razor".Length], StringComparison.Ordinal);

static bool IsCodeBehind(string path) => path.EndsWith(".razor.cs", StringComparison.OrdinalIgnoreCase);

static (string Namespace, bool Partial)? ComponentClass(SyntaxTree tree)
{
    var name = Path.GetFileNameWithoutExtension(tree.FilePath[..^3]);
    var matches = tree.GetRoot().DescendantNodes(n => n is CompilationUnitSyntax or BaseNamespaceDeclarationSyntax)
        .OfType<ClassDeclarationSyntax>().Where(c => c.Identifier.ValueText == name && c.Arity == 0 &&
            !c.Modifiers.Any(SyntaxKind.FileKeyword)).ToArray();
    if (matches.Length != 1) return null;
    // Keep the synthetic prefix on a single line even for multiline namespaces.
    var ns = string.Join(".", matches[0].Ancestors().OfType<BaseNamespaceDeclarationSyntax>()
        .Reverse().Select(n => string.Concat(n.Name.DescendantTokens().Select(t => t.Text))));
    return (ns, matches[0].Modifiers.Any(SyntaxKind.PartialKeyword));
}

static string ComponentSource(string path, string text, Dictionary<string, string> components, SourceMap map, string? codeNamespace)
{
    var name = Path.GetFileNameWithoutExtension(path);
    if (text.Length == 0 || IsImports(path) || !SyntaxFacts.IsValidIdentifier(name)) return "";
    var projection = new ComponentPass();
    var engine = RazorProjectEngine.Create(RazorConfiguration.Default, RazorProjectFileSystem.Empty,
        builder => builder.Features.Add(projection));
    // A literal BOM hides the first Razor directive. Keep its width for the original offsets.
    static RazorSourceDocument Document(string source, string file) =>
        RazorSourceDocument.Create(source.StartsWith('\uFEFF') ? " " + source[1..] : source, file);
    var imports = components.Where(p => IsImports(p.Key) && InScope(path, p.Key))
        .OrderBy(p => p.Key.Length).Select(p => Document(p.Value, p.Key));
    engine.Process(Document(text, path), RazorFileKind.Component, [.. imports], []);
    var body = text.Select(c => c is '\n' or '\r' ? c : ' ').ToArray();
    var output = new StringBuilder();
    void Insert(string value)
    {
        map.Inserted.Add(new(output.Length, value.Length));
        output.Append(value);
    }
    var partial = codeNamespace != null && projection.CanPair &&
        (projection.Namespace == null || projection.Namespace == codeNamespace);
    var ns = projection.Namespace ?? codeNamespace;
    Insert(projection.Prefix + (string.IsNullOrEmpty(ns) ? "" : $"namespace {ns};")
        + (partial ? "partial" : "file") + $" class {name} {{");
    // Keep @code members outside one continuous render scope. Each section
    // preserves the original whitespace and occupies the same physical lines.
    void Section(bool render)
    {
        int cursor = 0;
        bool opened = false;
        foreach (var (span, inRender, terminate) in projection.Spans)
        {
            if (inRender != render) continue;
            output.Append(body.AsSpan(cursor, span.Start - cursor));
            if (render && !opened) Insert("void BuildRenderTree(){");
            opened = true;
            var fragment = text.AsSpan(span.Start, span.Length).TrimEnd("\r\n");
            output.Append(fragment);
            if (terminate) Insert(";");
            cursor = span.Start + fragment.Length;
        }
        if (render) Insert("}");
        output.Append(body.AsSpan(cursor).TrimEnd("\r\n"));
    }
    Section(false);
    if (projection.Spans.Any(s => s.Render))
    {
        map.SectionLines = SourceText.From(output.ToString()).Lines.Count;
        map.Inserted.Add(new(output.Length, body.AsSpan().TrimEnd("\r\n").Length + 1));
        output.Append('\n');
        Section(true);
    }
    return output.Append('}').ToString();
}

static string? Member(ExpressionSyntax? expr) => expr switch
{
    SimpleNameSyntax id => id.Identifier.ValueText,
    MemberAccessExpressionSyntax access => Member(access.Expression) is string left
        ? $"{left}.{access.Name.Identifier.ValueText}" : access.Name.Identifier.ValueText,
    MemberBindingExpressionSyntax binding => binding.Name.Identifier.ValueText,
    AwaitExpressionSyntax awaited => Member(awaited.Expression),
    ThisExpressionSyntax => "this",
    _ => null
};

static string? Recipient(ExpressionSyntax call)
{
    while (call.Parent is AwaitExpressionSyntax or ParenthesizedExpressionSyntax or ConditionalAccessExpressionSyntax)
        call = (ExpressionSyntax)call.Parent;
    return call.Parent switch
    {
        EqualsValueClauseSyntax { Parent: VariableDeclaratorSyntax variable } => variable.Identifier.ValueText,
        AssignmentExpressionSyntax assign => Member(assign.Left),
        ReturnStatementSyntax => "return",
        _ => null
    };
}

static string Owner(SyntaxNode node)
{
    foreach (var parent in node.Ancestors())
    {
        if (parent is AnonymousFunctionExpressionSyntax) return "<anonymous>";
        if (parent is MethodDeclarationSyntax method) return method.Identifier.ValueText;
        if (parent is LocalFunctionStatementSyntax local) return local.Identifier.ValueText;
        if (parent is ConstructorDeclarationSyntax ctor) return ctor.Identifier.ValueText;
        if (parent is PropertyDeclarationSyntax prop) return prop.Identifier.ValueText;
    }
    return "<module>";
}

static SyntaxNode? Scope(SyntaxNode node) => node.Ancestors().FirstOrDefault(n =>
    n is BaseMethodDeclarationSyntax or LocalFunctionStatementSyntax or AnonymousFunctionExpressionSyntax);

// Exclude names that may be reassigned, including in closures or through aliases.
static HashSet<string> Writes(SyntaxNode owner)
{
    var names = new HashSet<string>();
    foreach (var node in owner.DescendantNodes())
    {
        var target = node switch
        {
            AssignmentExpressionSyntax a => a.Left,
            ArgumentSyntax a when a.RefKindKeyword.Kind() is SyntaxKind.RefKeyword or SyntaxKind.OutKeyword => a.Expression,
            RefExpressionSyntax r => r.Expression,
            PrefixUnaryExpressionSyntax p when p.Kind() is SyntaxKind.PreIncrementExpression
                or SyntaxKind.PreDecrementExpression or SyntaxKind.AddressOfExpression => p.Operand,
            PostfixUnaryExpressionSyntax p when p.Kind() is SyntaxKind.PostIncrementExpression
                or SyntaxKind.PostDecrementExpression => p.Operand,
            _ => null
        };
        if (target is null or MemberAccessExpressionSyntax or ElementAccessExpressionSyntax) continue;
        foreach (var id in target.DescendantNodesAndSelf().OfType<IdentifierNameSyntax>())
            names.Add(id.Identifier.ValueText);
    }
    return names;
}

static ExpressionSyntax Unwrap(ExpressionSyntax expr)
{
    while (expr is ParenthesizedExpressionSyntax p) expr = p.Expression;
    return expr;
}

// Keep the first direct test of the call or its unchanged result in the same function.
static Dictionary<TextSpan, StatementSyntax> CallConsumers(SyntaxNode root, SemanticModel model,
    Dictionary<SyntaxNode, HashSet<string>> writes)
{
    var consumers = new Dictionary<TextSpan, StatementSyntax>();
    void Record(ExpressionSyntax expr, StatementSyntax guard)
    {
        expr = Unwrap(expr);
        if (expr is IdentifierNameSyntax id)
        {
            if (Scope(id) is not { } owner ||
                model.GetSymbolInfo(id).Symbol is not ILocalSymbol { RefKind: RefKind.None } local ||
                local.DeclaringSyntaxReferences.FirstOrDefault()?.GetSyntax() is not
                    VariableDeclaratorSyntax { Initializer.Value: { } init } decl ||
                decl.Span.End > id.SpanStart || Scope(decl) != owner) return;
            if (!writes.TryGetValue(owner, out var names)) writes[owner] = names = Writes(owner);
            if (names.Contains(local.Name) || model.GetConversion(init).IsUserDefined) return;
            expr = Unwrap(init);
        }
        if (expr is AwaitExpressionSyntax awaited) expr = Unwrap(awaited.Expression);
        if (expr is InvocationExpressionSyntax call) consumers.TryAdd(call.Span, guard);
    }

    foreach (var node in root.DescendantNodes())
    {
        if (node is SwitchStatementSyntax selection) Record(selection.Expression, selection);
        if (node is not IfStatementSyntax branch) continue;
        var test = Unwrap(branch.Condition);
        if (test is PrefixUnaryExpressionSyntax unary && unary.IsKind(SyntaxKind.LogicalNotExpression))
            Record(unary.Operand, branch);
        else if (test is BinaryExpressionSyntax binary && binary.Kind() is
            SyntaxKind.EqualsExpression or SyntaxKind.NotEqualsExpression or SyntaxKind.LessThanExpression or
            SyntaxKind.LessThanOrEqualExpression or SyntaxKind.GreaterThanExpression or SyntaxKind.GreaterThanOrEqualExpression)
        {
            Record(binary.Left, branch);
            Record(binary.Right, branch);
        }
        else Record(test, branch);
    }
    return consumers;
}

static bool InsideNameOf(IdentifierNameSyntax id, SemanticModel model) =>
    id.Ancestors().OfType<InvocationExpressionSyntax>().Any(invocation =>
        invocation.Expression is IdentifierNameSyntax { Identifier.ValueText: "nameof" } &&
        model.GetOperation(invocation) is INameOfOperation);

static string? LiteralConstant(IFieldSymbol field)
{
    if (!field.IsConst || !field.HasConstantValue || field.Type.TypeKind == TypeKind.Enum ||
        field.DeclaringSyntaxReferences.FirstOrDefault()?.GetSyntax() is not
            VariableDeclaratorSyntax { Initializer.Value: { } init }) return null;
    var expr = Unwrap(init);
    if (expr is PrefixUnaryExpressionSyntax unary &&
        unary.Kind() is SyntaxKind.UnaryPlusExpression or SyntaxKind.UnaryMinusExpression) expr = unary.Operand;
    if (expr is not LiteralExpressionSyntax) return null;
    return field.ConstantValue switch
    {
        string => "<string>",
        bool value => value ? "true" : "false",
        sbyte or byte or short or ushort or int or uint or long or ulong =>
            Convert.ToString(field.ConstantValue, System.Globalization.CultureInfo.InvariantCulture),
        _ => null
    };
}

static ExpressionSyntax? BaseOf(ExpressionSyntax? expr)
{
    while (expr is MemberAccessExpressionSyntax access) expr = access.Expression;
    return expr is IdentifierNameSyntax or ThisExpressionSyntax ? expr : null;
}

List<Derivation>? Derivations(VariableDeclaratorSyntax local, SyntaxNode owner, SemanticModel model, HashSet<string> writes)
{
    List<Derivation>? chain = null;
    while (local.Initializer?.Value is { } init && chain?.Count != 6)
    {
        var source = Unwrap(init);
        var op = "copy";
        if (source is BinaryExpressionSyntax binary)
        {
            op = binary.OperatorToken.ValueText;
            if (op is not ("+" or "-" or "*" or "/" or "%") ||
                model.GetSymbolInfo(binary).Symbol is IMethodSymbol { MethodKind: MethodKind.UserDefinedOperator }) break;
            if (binary.Right is LiteralExpressionSyntax) source = Unwrap(binary.Left);
            else if (binary.Left is LiteralExpressionSyntax) source = Unwrap(binary.Right);
            else break;
        }
        else if (source is CastExpressionSyntax cast)
        {
            if (model.GetConversion(cast.Expression).IsUserDefined) break;
            op = "cast";
            source = Unwrap(cast.Expression);
        }
        else if (source is AwaitExpressionSyntax awaited)
        {
            op = "await";
            source = Unwrap(awaited.Expression);
        }
        var root = BaseOf(source);
        VariableDeclaratorSyntax? previous = null;
        bool? forwarded = null;
        if (root is IdentifierNameSyntax id)
        {
            var symbol = model.GetSymbolInfo(id).Symbol;
            if (writes.Contains(id.Identifier.ValueText) || symbol?.DeclaringSyntaxReferences.Length != 1
                || symbol.DeclaringSyntaxReferences[0].GetSyntax() is not { } decl || Scope(decl) != owner) break;
            if (symbol is IParameterSymbol { RefKind: RefKind.None })
            {
                if (source == root) forwarded = true;
            }
            else if (decl is VariableDeclaratorSyntax v && v.Span.End < source.SpanStart)
            {
                if (source == root) previous = v;
            }
            else break;
        }
        else if (root is not ThisExpressionSyntax) break;
        (chain ??= []).Insert(0, new(Member(source)!, local.Identifier.ValueText, op,
            Line(local.GetLocation()), forwarded));
        if (previous == null) break;
        local = previous;
    }
    return chain;
}

Binding Bind(ExpressionSyntax input, string parameter, SemanticModel model,
    Dictionary<SyntaxNode, HashSet<string>> writes)
{
    bool? forwarded = null;
    int? source = null;
    List<Derivation>? derivations = null;
    if (input is IdentifierNameSyntax id && Scope(input) is { } owner
        && owner is not AnonymousFunctionExpressionSyntax
        && model.GetSymbolInfo(id).Symbol is ISymbol symbol && symbol is IParameterSymbol or ILocalSymbol
        && symbol.DeclaringSyntaxReferences.FirstOrDefault()?.GetSyntax() is { } decl && Scope(decl) == owner)
    {
        if (!writes.TryGetValue(owner, out var names)) writes[owner] = names = Writes(owner);
        if (!names.Contains(id.Identifier.ValueText))
        {
            if (symbol is IParameterSymbol { RefKind: RefKind.None }) forwarded = true;
            if (decl is VariableDeclaratorSyntax { Initializer.Value: { } init } variable && decl.Span.End < id.SpanStart)
            {
                if (init is AwaitExpressionSyntax awaited) init = awaited.Expression;
                if (init is InvocationExpressionSyntax producer)
                    source = Line(producer.GetLocation());
                else derivations = Derivations(variable, owner, model, names);
            }
        }
    }
    return new(Member(input)!, parameter, forwarded, source, derivations);
}

List<Binding>? Bindings(InvocationExpressionSyntax call, string[] parameters, SemanticModel model,
    Dictionary<SyntaxNode, HashSet<string>> writes)
{
    List<Binding>? result = null;
    var arguments = call.ArgumentList.Arguments;
    for (var i = 0; i < arguments.Count; i++)
    {
        var arg = arguments[i];
        if (parameters[i].Length == 0 || BaseOf(arg.Expression) == null) continue;
        (result ??= []).Add(Bind(arg.Expression, parameters[i], model, writes));
    }
    return result;
}

static string[] Parameters(InvocationExpressionSyntax call, IMethodSymbol method) =>
    call.ArgumentList.Arguments.Select((arg, i) =>
    {
        var param = arg.NameColon != null
            ? method.Parameters.FirstOrDefault(p => p.Name == arg.NameColon.Name.Identifier.ValueText)
            : method.Parameters.ElementAtOrDefault(i);
        if (param == null || param.IsParams || param.RefKind != RefKind.None) return "";
        return method.PartialImplementationPart?.Parameters[param.Ordinal].Name ?? param.Name;
    }).ToArray();

static string Qualified(ISymbol symbol)
{
    if (symbol is IMethodSymbol { AssociatedSymbol: { } member }) return Qualified(member);
    if (symbol is INamespaceSymbol ns) return ns.IsGlobalNamespace ? "" : ns.ToDisplayString();
    var owner = symbol.ContainingSymbol;
    var prefix = owner is INamedTypeSymbol or INamespaceSymbol or IMethodSymbol ? Qualified(owner) : "";
    var name = symbol is IMethodSymbol { MethodKind: MethodKind.Constructor or MethodKind.StaticConstructor }
        ? symbol.ContainingType.Name : symbol.Name;
    return prefix.Length == 0 ? name : $"{prefix}::{name}";
}

static string? CallableId(IMethodSymbol method)
{
    method = (method.ReducedFrom ?? method).OriginalDefinition;
    var module = method.ContainingAssembly.Name;
    if (method.Locations.FirstOrDefault(l => l.IsInSource) is { SourceTree: { } tree } location)
    {
        // Documentation IDs alone collide for file-local types and their nested classes.
        module = Path.IsPathRooted(tree.FilePath)
            ? Convert.ToHexStringLower(SHA256.HashData(Encoding.UTF8.GetBytes(tree.FilePath))) : tree.FilePath;
        if (method.MethodKind == MethodKind.LocalFunction)
        {
            // Blocks may declare identical local functions. Keep the lexical path stable across formatting edits.
            var declaration = tree.GetRoot().FindNode(location.SourceSpan);
            var path = declaration.AncestorsAndSelf().Where(n => n.Parent != null)
                .Select(n => n.Parent!.ChildNodes().TakeWhile(child => child != n).Count());
            return $"{module}:{Qualified(method)}:{string.Join('.', path)}:{method.ToDisplayString()}";
        }
    }
    return method.GetDocumentationCommentId() is { } id ? $"{module}:{id}" : null;
}

int[]? InvocationSpan(InvocationExpressionSyntax call, SourceMap map)
{
    var start = call.SpanStart;
    // Roslyn starts the invocation in x?.M() at the dot. Include its receiver.
    foreach (var access in call.Ancestors().OfType<ConditionalAccessExpressionSyntax>())
        if (access.WhenNotNull.SpanStart == start) start = access.SpanStart;
    return SourceSpan(call, TextSpan.FromBounds(start, call.Span.End), map);
}

int[]? NameSpan(InvocationExpressionSyntax call, SourceMap map)
{
    var name = Unwrap(call.Expression) switch
    {
        SimpleNameSyntax id => id,
        MemberAccessExpressionSyntax access => access.Name,
        MemberBindingExpressionSyntax binding => binding.Name,
        _ => null
    };
    return name == null ? null : SourceSpan(call, name.Identifier.Span, map);
}

int[]? SourceSpan(SyntaxNode node, TextSpan span, SourceMap map)
{
    if (node.ContainsDiagnostics || span.IsEmpty) return null;
    var from = map.Original(span.Start);
    var to = map.Original(span.End);
    if (components.TryGetValue(node.SyntaxTree.FilePath, out var razor))
    {
        if (from < 0 || to > razor.Length || to - from != span.Length ||
            !razor.AsSpan(from, span.Length).SequenceEqual(node.SyntaxTree.GetText().ToString(span))) return null;
    }
    return [from, to];
}

void Structure(SyntaxNode node, SemanticModel model, List<Declaration> symbols, List<Link> links)
{
    void Connect(string kind, ISymbol? target, ISymbol? owner, Location? declaration = null)
    {
        var source = target?.Locations.FirstOrDefault(l => l.IsInSource);
        if (source?.SourceTree?.FilePath is not { Length: > 0 } file) return;
        links.Add(new(owner == null ? "<module>" : Qualified(owner), kind,
            Line(declaration ?? node.GetLocation()), Qualified(target!), file, Line(source)));
    }

    switch (node)
    {
        case BaseTypeSyntax baseType when baseType.Parent?.Parent is TypeDeclarationSyntax type:
            var target = model.GetTypeInfo(baseType.Type).Type;
            Connect(target?.TypeKind == TypeKind.Interface && type is not InterfaceDeclarationSyntax
                ? "implements" : "extends", target, model.GetDeclaredSymbol(type));
            return;
        case BaseObjectCreationExpressionSyntax creation:
            // Inside a lambda the dependency needs the same execution evidence as a field write.
            if (Owner(creation) == "<anonymous>") return;
            Connect("instantiates", model.GetTypeInfo(creation).Type, model.GetEnclosingSymbol(creation.SpanStart));
            return;
        // Razor imports are projected into a synthetic prefix and may be inherited.
        case UsingDirectiveSyntax or BaseNamespaceDeclarationSyntax
            when model.SyntaxTree.FilePath.EndsWith(".razor", StringComparison.OrdinalIgnoreCase):
            return;
        case UsingDirectiveSyntax { Name: { } name }:
            if (model.GetSymbolInfo(name).Symbol is INamedTypeSymbol imported)
                Connect("imports", imported, null);
            return;
    }
    var kind = node switch
    {
        BaseNamespaceDeclarationSyntax => "namespace",
        InterfaceDeclarationSyntax => "interface",
        StructDeclarationSyntax => "struct",
        RecordDeclarationSyntax => "record",
        ClassDeclarationSyntax => "class",
        EnumDeclarationSyntax => "enum",
        EnumMemberDeclarationSyntax => "field",
        DelegateDeclarationSyntax => "delegate",
        MethodDeclarationSyntax => "method",
        LocalFunctionStatementSyntax => "function",
        ConstructorDeclarationSyntax => "constructor",
        PropertyDeclarationSyntax => "property",
        EventDeclarationSyntax => "event",
        VariableDeclaratorSyntax v when v.Parent?.Parent is EventFieldDeclarationSyntax => "event",
        VariableDeclaratorSyntax v when v.Parent?.Parent is FieldDeclarationSyntax => "field",
        _ => null
    };
    if (kind == null || model.GetDeclaredSymbol(node) is not { } symbol) return;
    // Use the identifier location, as on semantic references, even after attributes.
    var start = symbol.Locations.FirstOrDefault(l => l.SourceTree == model.SyntaxTree && node.Span.Contains(l.SourceSpan));
    if (start == null) return;
    var signature = symbol is IMethodSymbol method
        ? $"({string.Join(", ", method.Parameters.Select(p => p.Name))})" : null;
    symbols.Add(new(Qualified(symbol), kind, Line(start), Line(node.GetLocation(), end: true), signature,
        symbol is IMethodSymbol callable ? CallableId(callable) : null));
    // A type can rely on a default interface implementation despite having
    // an unrelated method with the same name and arity.
    if (symbol is IMethodSymbol { MethodKind: MethodKind.Ordinary, ContainingType.TypeKind: not TypeKind.Interface } impl)
    {
        foreach (var contract in impl.ContainingType.AllInterfaces)
        foreach (var member in contract.GetMembers(impl.Name).OfType<IMethodSymbol>())
            if (member.Locations.Any(l => l.IsInSource) &&
                SymbolEqualityComparer.Default.Equals(impl.ContainingType.FindImplementationForInterfaceMember(member), impl))
                Connect("implements", member, impl, start);
    }
}

static string? TaskType(ITypeSymbol? type)
{
    if (type?.Name is not ("Task" or "ValueTask") || type.TypeKind == TypeKind.Error ||
        type.ContainingNamespace?.ToDisplayString() != "System.Threading.Tasks" ||
        !type.Locations.Any(l => l.IsInMetadata)) return null;
    return type.Name == "Task" ? "task" : "value_task";
}

// A pair of adjacent calls in one block is a static path, not a successful commit.
FileReplacement? Replacement(InvocationExpressionSyntax write, IMethodSymbol? method, SemanticModel model)
{
    if (method?.Name is not ("WriteAllBytes" or "WriteAllText") ||
        method.ContainingType.ToDisplayString() != "System.IO.File" ||
        !method.Locations.Any(l => l.IsInMetadata) ||
        write.Parent is not ExpressionStatementSyntax { Parent: BlockSyntax block } stmt ||
        block.Statements.ElementAtOrDefault(block.Statements.IndexOf(stmt) + 1)
            is not ExpressionStatementSyntax { Expression: InvocationExpressionSyntax move } ||
        model.GetSymbolInfo(move).Symbol is not IMethodSymbol { Name: "Move" } target ||
        !SymbolEqualityComparer.Default.Equals(method.ContainingType, target.ContainingType) ||
        model.AnalyzeControlFlow(stmt)?.StartPointIsReachable != true)
        return null;
    static ISymbol? Arg(SemanticModel model, InvocationExpressionSyntax node, string parameter)
    {
        if (model.GetOperation(node) is not IInvocationOperation op) return null;
        return op.Arguments.FirstOrDefault(a => a.Parameter?.Name == parameter)?.Value switch
        {
            ILocalReferenceOperation local => local.Local,
            IParameterReferenceOperation arg => arg.Parameter,
            _ => null
        };
    }
    var temp = Arg(model, write, "path");
    var destination = Arg(model, move, "destFileName");
    var value = Arg(model, write, method.Parameters[1].Name);
    if (temp == null || destination == null || value == null ||
        !SymbolEqualityComparer.Default.Equals(temp, Arg(model, move, "sourceFileName")) ||
        SymbolEqualityComparer.Default.Equals(temp, destination) ||
        write.ArgumentList.Arguments.Any(a => a.Expression is not (IdentifierNameSyntax or LiteralExpressionSyntax)) ||
        move.ArgumentList.Arguments.Any(a => a.Expression is not (IdentifierNameSyntax or LiteralExpressionSyntax)))
        return null;
    return new(temp.Name, destination.Name, value.Name, Line(move.GetLocation()) - Line(write.GetLocation()));
}

IEnumerable<Fact> Analyze(SemanticModel model, List<Declaration> symbols, List<Link> links, SourceMap map)
{
    var writes = new Dictionary<SyntaxNode, HashSet<string>>();
    var callbacks = new CallbackAnalysis(model, map, location => Line(location), Writes);
    var root = model.SyntaxTree.GetRoot();
    var consumers = CallConsumers(root, model, writes);
    foreach (var node in root.DescendantNodes())
    {
        Structure(node, model, symbols, links);
        Fact Describe(string kind, string name, ISymbol? symbol = null, string? args = null, string? result = null,
            List<Binding>? bindings = null, string? detail = null, List<Binding>? sinks = null, string? typed = null,
            string[]? parameters = null)
        {
            var target = symbol?.Locations.FirstOrDefault(l => l.IsInSource);
            var owner = Owner(node);
            var callback = owner == "<anonymous>" && Scope(node) is AnonymousFunctionExpressionSyntax lambda
                ? callbacks.Describe(lambda, node) : null;
            return new(owner, kind, name, Line(node.GetLocation()),
                target?.SourceTree?.FilePath, target == null ? null : Line(target), args, result, bindings, detail, sinks,
                callback == null ? null : [callback.line, callback.column],
                typed == null ? null : new AsyncType(map.Original(node.Span.End), typed),
                kind is "call" or "unknown_call" && node is InvocationExpressionSyntax invocation
                    ? InvocationSpan(invocation, map) : null,
                symbol is IMethodSymbol method && kind == "call" ? CallableId(method) : null,
                parameters is { Length: > 0 } ? parameters : null, callback: callback);
        }

        switch (node)
        {
            case BaseObjectCreationExpressionSyntax constructed when Owner(constructed) == "<anonymous>":
                if (model.GetTypeInfo(constructed).Type is { } created &&
                    created.Locations.Any(l => l.IsInSource))
                    yield return Describe("instantiates", Qualified(created), created);
                break;
            case InvocationExpressionSyntax call:
                var method = model.GetSymbolInfo(call).Symbol as IMethodSymbol;
                var resolved = method != null && method.MethodKind != MethodKind.DelegateInvoke;
                var name = resolved ? $"{method!.ContainingType?.Name}.{method.Name}" : Member(call.Expression);
                if (name == null) break;
                var args = string.Join(", ", call.ArgumentList.Arguments.Select(a => Member(a.Expression)).OfType<string>());
                var local = resolved && method!.Locations.Any(l => l.IsInSource);
                List<Binding>? sinks = null;
                if (!local)
                    for (int i = 0; i < call.ArgumentList.Arguments.Count; ++i)
                    {
                        var arg = call.ArgumentList.Arguments[i];
                        if (arg.RefKindKeyword.RawKind == 0 && BaseOf(arg.Expression) != null)
                            (sinks ??= []).Add(Bind(arg.Expression, $"#{i+1}", model, writes));
                    }
                var asyncType = method?.Name is "Wait" or "WaitAll" or "WaitAny" && TaskType(method.ContainingType) == "task"
                    ? "blocking_wait" : TaskType(method?.ReturnType);
                var parameters = resolved ? Parameters(call, method!) : null;
                var consumer = local ? consumers.GetValueOrDefault(call.Span) : null;
                var fact = Describe(resolved ? "call" : "unknown_call", name,
                    resolved ? method!.PartialImplementationPart ?? method : null,
                    args.Length == 0 ? null : args, Recipient(call),
                    local ? Bindings(call, parameters!, model, writes) : null, sinks: sinks, typed: asyncType, parameters: parameters);
                yield return fact with
                {
                    replacement = Replacement(call, method, model),
                    name_span = fact.span == null ? null : NameSpan(call, map),
                    value_type = local && method!.ReturnType.TypeKind != TypeKind.Error
                        ? method.ReturnType.ToDisplayString(SymbolDisplayFormat.MinimallyQualifiedFormat) : null,
                    consumer_line = consumer == null ? null : Line(consumer.GetLocation()),
                    consumer_kind = consumer?.GetFirstToken().ValueText
                };
                if (method?.ContainingType is { Name: "File" } file && file.ToDisplayString() == "System.IO.File")
                    yield return Describe("storage", name);
                if (method?.Name is "Add" or "AddRange" or "Clear" or "Remove" or "RemoveAt" or "RemoveRange" or "Enqueue" or "Dequeue"
                    && method.ContainingType?.ContainingNamespace?.ToDisplayString() == "System.Collections.Generic")
                    yield return Describe("write", Member(call.Expression) ?? name);
                break;
            case IdentifierNameSyntax id:
                var symbol = model.GetSymbolInfo(id).Symbol;
                if (symbol is IPropertySymbol { Name: "Result" } property && TaskType(property.ContainingType) != null &&
                    id.Parent is MemberAccessExpressionSyntax { Parent: not InvocationExpressionSyntax } member && member.Name == id &&
                    !InsideNameOf(id, model))
                    yield return Describe("async", $"{property.ContainingType.Name}.Result", typed: "blocking_result");
                if (symbol is not (IFieldSymbol or IPropertySymbol or IEventSymbol)) break;
                if (symbol.IsImplicitlyDeclared || !symbol.Locations.Any(l => l.IsInSource)) break;
                SyntaxNode access = id.Parent is MemberAccessExpressionSyntax m && m.Name == id ? m : id;
                var write = access.Parent is AssignmentExpressionSyntax a && a.Left == access
                    || access.Parent is PostfixUnaryExpressionSyntax or PrefixUnaryExpressionSyntax &&
                        access.Parent.Kind() is SyntaxKind.PostIncrementExpression or SyntaxKind.PostDecrementExpression
                            or SyntaxKind.PreIncrementExpression or SyntaxKind.PreDecrementExpression;
                string? handler = null;
                if (symbol is IEventSymbol && write && access.Parent is AssignmentExpressionSyntax assignment &&
                    (assignment.IsKind(SyntaxKind.AddAssignmentExpression) || assignment.IsKind(SyntaxKind.SubtractAssignmentExpression)))
                {
                    // A method group is a reference, never a call. Preserve overload selection
                    // and let the existing dependency index remap a moved declaration.
                    handler = "unresolved";
                    if (model.GetOperation(assignment) is IEventAssignmentOperation {
                            HandlerValue: IDelegateCreationOperation { Target: IMethodReferenceOperation reference } } &&
                        reference.Method is { MethodKind: MethodKind.Ordinary } callback &&
                        callback.Locations.FirstOrDefault(l => l.IsInSource) is { SourceTree: { } tree } location &&
                        CallableId(callback) is { } identity)
                    {
                        handler = identity;
                        if (Owner(id) == "<anonymous>")
                            yield return Describe("references", Qualified(callback), callback);
                        else
                            links.Add(new(Owner(id), "references",
                                Line(id.GetLocation()), Qualified(callback), tree.FilePath, Line(location)));
                    }
                }
                var accessFact = Describe(symbol.Kind == SymbolKind.Event ? "event" : write ? "write" : "read",
                    $"{symbol.ContainingType.Name}.{symbol.Name}", symbol, detail: handler,
                    bindings: write && access.Parent is AssignmentExpressionSyntax set &&
                        set.IsKind(SyntaxKind.SimpleAssignmentExpression) && BaseOf(set.Right) != null
                        ? [Bind(set.Right, "write", model, writes)] : null);
                if (!write && !InsideNameOf(id, model) && SourceSpan(id, id.Identifier.Span, map) is { } span)
                {
                    var valueType = symbol switch { IFieldSymbol f => f.Type, IPropertySymbol p => p.Type, _ => null };
                    accessFact = accessFact with {
                        span = span,
                        constant = symbol is IFieldSymbol field ? LiteralConstant(field) : null,
                        value_type = valueType?.TypeKind == TypeKind.Error ? null :
                            valueType?.ToDisplayString(SymbolDisplayFormat.MinimallyQualifiedFormat)
                    };
                }
                yield return accessFact;
                break;
            case IfStatementSyntax or SwitchStatementSyntax or ConditionalExpressionSyntax:
                yield return Describe("guard", node is ConditionalExpressionSyntax ? "?:" : node.GetFirstToken().ValueText);
                break;
            case CatchClauseSyntax or ThrowStatementSyntax or ThrowExpressionSyntax:
                var exception = node switch
                {
                    CatchClauseSyntax c => c.Declaration?.Type,
                    ThrowStatementSyntax t => t.Expression,
                    ThrowExpressionSyntax t => t.Expression,
                    _ => null
                };
                var type = exception == null ? null : model.GetTypeInfo(exception).Type;
                yield return Describe("error", node.GetFirstToken().ValueText,
                    detail: type is { TypeKind: TypeKind.Class } ? type.Name : null);
                break;
            case ReturnStatementSyntax or ArrowExpressionClauseSyntax
                { Parent: MethodDeclarationSyntax or LocalFunctionStatementSyntax, Expression: BaseObjectCreationExpressionSyntax }:
                var expression = node is ReturnStatementSyntax ret ? ret.Expression : ((ArrowExpressionClauseSyntax)node).Expression;
                var returned = expression == null ? null : Unwrap(expression);
                // Passing an unchanged parameter to a constructor does not prove a field assignment.
                if (returned is BaseObjectCreationExpressionSyntax { ArgumentList.Arguments:
                        [{ Expression: IdentifierNameSyntax input, RefKindKeyword.RawKind: 0 }] } creation &&
                    model.GetSymbolInfo(creation).Symbol is IMethodSymbol { MethodKind: MethodKind.Constructor } ctor &&
                    Bind(input, "return", model, writes) is { forwarded: true } argument)
                {
                    var typeName = ctor.ContainingType.Name;
                    var line = Line(creation.GetLocation());
                    yield return Describe("return", typeName, detail: typeName, bindings:
                        [new(typeName, "return", null, null, [new(argument.input, typeName, "new", line, true)])]);
                    break;
                }
                if (node is ArrowExpressionClauseSyntax) break;
                var binding = returned is IdentifierNameSyntax ? Bind(returned, "return", model, writes) : null;
                yield return Describe("return", Member(expression) ?? "return",
                    bindings: binding is { derivations: not null } or { forwarded: true } or { source_line: not null } ? [binding] : null,
                    detail: BaseOf(returned) != null ? Member(returned) : null);
                break;
        }
    }
}

record Batch(string[] files, string[] changed, string[]? edited, Dictionary<string, string>? sources);
record Declaration(string name, string kind, int line, int end, string? signature, string? symbol_id);
record Link(string owner, string kind, int line, string name, string target_file, int target_line);
record Derivation(string input, string output, string operation, int line, bool? forwarded);
record Binding(string input, string parameter, bool? forwarded, int? source_line, List<Derivation>? derivations);
record AsyncType(int end, string kind);
record Fact(string owner, string kind, string name, int line, string? target_file, int? target_line, string? arguments,
    string? result, List<Binding>? bindings, string? detail, List<Binding>? sinks, int[]? closure, AsyncType? typed,
    int[]? span, string? symbol_id, string[]? argument_parameters, FileReplacement? replacement = null,
    int[]? name_span = null, string? value_type = null, int? consumer_line = null, string? consumer_kind = null,
    string? constant = null, Callback? callback = null);
record FileReplacement(string temporary, string destination, string input, int move_delta);

sealed class SourceMap
{
    public int WebWidth;
    public int SectionLines;
    public List<TextSpan> Inserted { get; } = [];
    public int Line(int line) => line >= SectionLines ? line - SectionLines + 1 : line + 1;
    public int Original(int offset)
    {
        offset = Math.Max(0, offset - WebWidth);
        int original = offset;
        foreach (var span in Inserted)
        {
            if (span.Start >= offset) break;
            original -= span.Length;
        }
        return original;
    }
}

// Capture source-backed C# before the SDK lowers component directives and
// synthesizes render-builder calls. Razor comments can split one expression.
sealed class ComponentPass : RazorEngineFeatureBase, IRazorDirectiveClassifierPass
{
    public int Order => -1;
    public string Prefix { get; private set; } = "";
    public string? Namespace { get; private set; }
    public bool CanPair { get; private set; } = true;
    public List<(TextSpan Span, bool Render, bool Terminate)> Spans { get; } = [];

    // The .NET 10 SDK added the cancellation parameter after the first feature band.
    public void Execute(RazorCodeDocument code, DocumentIntermediateNode document, CancellationToken token) =>
        Execute(code, document);

    public void Execute(RazorCodeDocument code, DocumentIntermediateNode document)
    {
        if (document.FindPrimaryNamespace() is not { } ns || document.FindPrimaryMethod() is not { } body) return;
        var imports = ns.Children.OfType<UsingDirectiveIntermediateNode>().Select(u => $"using {u.Content};");
        var directive = body.Children.OfType<DirectiveIntermediateNode>()
            .LastOrDefault(d => d.DirectiveName == "namespace");
        Namespace = directive?.Tokens.FirstOrDefault()?.Content;
        // An imported namespace is relative to the directory of _Imports.razor.
        if (directive is { IsImported: true, Source.FilePath: { } file } && code.Source.FilePath is { } path)
        {
            var folders = path[(file.LastIndexOf('/') + 1)..(path.LastIndexOf('/') + 1)];
            foreach (var folder in folders.Split('/', StringSplitOptions.RemoveEmptyEntries))
            {
                // Don't silently bind to a parent namespace if a folder needs SDK sanitization.
                if (!SyntaxFacts.IsValidIdentifier(folder)) { CanPair = false; break; }
                Namespace += "." + folder;
            }
        }
        Prefix = string.Concat(imports);
        Visit(body, true);
    }

    void Visit(IntermediateNode node, bool render)
    {
        if (node.IsImported) return;
        if (node is DirectiveIntermediateNode directive)
        {
            render = false;
            if (directive.DirectiveName is not ("inject" or "code" or "functions")) return;
        }
        foreach (var child in node.Children)
        {
            if (child is (CSharpIntermediateToken or DirectiveTokenIntermediateNode) &&
                child.Source is { Length: > 0 } source)
            {
                var terminate = child == node.Children[^1] && node is CSharpExpressionIntermediateNode
                    or CSharpExpressionAttributeValueIntermediateNode or DirectiveIntermediateNode { DirectiveName: "inject" };
                Spans.Add((new(source.AbsoluteIndex, source.Length), render, terminate));
            }
            else Visit(child, render);
        }
    }
}
