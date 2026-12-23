using System.Runtime.CompilerServices;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.FlowAnalysis;
using Microsoft.CodeAnalysis.Operations;
using Microsoft.CodeAnalysis.Text;

// This request reads only trees in the live worker. Never load a file by the
// caller's path or recompile a second, possibly different, project snapshot.
sealed class MethodGraph(Func<IMethodSymbol, string?> callableId)
{
    record Request(string op, int version, ulong? id, string generation, string file,
        string sha256, string symbol_id, int[] span);

    readonly ConditionalWeakTable<CSharpCompilation, Diagnostic[]> errors = new();

    public object Query(JsonElement data, CSharpCompilation compilation,
        Dictionary<string, SyntaxTree> trees, Dictionary<string, SourceMap> maps)
    {
        Request? request;
        try { request = data.Deserialize<Request>(); }
        catch (JsonException) { request = null; }
        if (request is not { span.Length: 2, file: not null, symbol_id: not null,
                             sha256: not null, generation: not null, id: not null })
            return new { op = "method_cfg", version = 1, status = "semantic_gap", reason = "bad_request" };

        object? diagnostics = null;
        object Answer(string status, string? reason = null, object? blocks = null, object? regions = null) =>
            new {
                request.op, request.version, request.id, request.generation, request.file, request.sha256,
                request.symbol_id, request.span, status, reason, diagnostics, blocks, regions,
                roslyn = typeof(CSharpCompilation).Assembly.GetName().Version!.ToString()
            };
        if (request.op != "method_cfg" || request.version != 1)
            return Answer("semantic_gap", "unsupported_protocol");
        if (!trees.TryGetValue(request.file, out var tree))
            return Answer("stale", "missing_tree");
        if (!request.file.EndsWith(".cs", StringComparison.OrdinalIgnoreCase) || maps[request.file].WebWidth != 0)
            return Answer("semantic_gap", "projected_source");

        var bytes = Encoding.UTF8.GetBytes(tree.GetText().ToString());
        if (Convert.ToHexStringLower(SHA256.HashData(bytes)) != request.sha256)
            return Answer("stale", "source_hash");
        if (request.span is not [>= 0, _] || request.span[0] >= request.span[1] || request.span[1] > tree.Length)
            return Answer("stale", "declaration_range");

        var model = compilation.GetSemanticModel(tree);
        var span = TextSpan.FromBounds(request.span[0], request.span[1]);
        if (tree.GetRoot().FindNode(span) is not MethodDeclarationSyntax method || method.Span != span ||
            model.GetDeclaredSymbol(method) is not { } symbol || callableId(symbol) != request.symbol_id)
            return Answer("stale", "declaration");
        // A duplicate declaration's diagnostic can sit outside the selected
        // range. Do not trust a documentation ID shared by multiple methods.
        if (symbol.ContainingType.GetMembers(symbol.Name).OfType<IMethodSymbol>()
            .Count(m => callableId(m) == request.symbol_id) > 1)
            return Answer("ambiguous", "multiple_declarations");
        // The v6 worker uses the compiler's default console output kind.
        // A missing entry point has no bearing on a method in a library.
        var failures = errors.GetValue(compilation, c =>
            c.GetDiagnostics().Where(d => d.Severity == DiagnosticSeverity.Error && d.Id != "CS5001").ToArray());
        var count = failures.Count(d => d.Location.SourceTree == tree && span.IntersectsWith(d.Location.SourceSpan));
        diagnostics = new { method_errors = count, other_errors = failures.Length - count };
        if (count != 0) return Answer("semantic_gap", "binding_errors");

        if (model.GetOperation(method) is not IMethodBodyOperation body)
            return Answer("semantic_gap", "no_method_body");
        var graph = ControlFlowGraph.Create(body);
        if (graph.Blocks.Length > 128) return Answer("limit", "block_limit");
        var regions = Regions(graph.Root).Select((r, i) => (r, i)).ToDictionary(x => x.r, x => x.i);
        var blocks = graph.Blocks.Select(b => Block(b, regions, model, method)).ToArray();
        return Answer("ok", blocks: blocks, regions: regions.Select(r => new {
            id = r.Value, kind = r.Key.Kind.ToString(), first = r.Key.FirstBlockOrdinal,
            last = r.Key.LastBlockOrdinal,
            parent = r.Key.EnclosingRegion is { } parent ? regions[parent] : (int?)null
        }).ToArray());
    }

    static IEnumerable<ControlFlowRegion> Regions(ControlFlowRegion region)
    {
        yield return region;
        foreach (var nested in region.NestedRegions)
        foreach (var item in Regions(nested))
            yield return item;
    }

    static object? Edge(ControlFlowBranch? edge, Dictionary<ControlFlowRegion, int> regions) =>
        edge is null ? null : new {
            to = edge.Destination?.Ordinal, kind = edge.Semantics.ToString(),
            @finally = edge.FinallyRegions.Select(r => regions[r]).ToArray()
        };

    object Block(BasicBlock block, Dictionary<ControlFlowRegion, int> regions,
        SemanticModel model, MethodDeclarationSyntax method)
    {
        var roots = block.Operations.AsEnumerable();
        if (block.BranchValue is { } branch) roots = roots.Append(branch);
        // Keep statement ranges and nested calls, including a call which
        // supplies a branch value. Never treat a lambda's body as executed.
        var operations = roots.SelectMany(root => root.DescendantsAndSelf()
            .Where(o => o == root || o is IInvocationOperation)).Select(o => Fact(o)).ToList();
        if (ExplicitExit(block, model) is { } exit) operations.Add(Fact(exit));
        return new {
            id = block.Ordinal, kind = block.Kind.ToString(), reachable = block.IsReachable,
            region = regions[block.EnclosingRegion], operations,
            condition_kind = block.ConditionKind.ToString(),
            condition = block.ConditionKind == ControlFlowConditionKind.None ? null
                : Condition(block.BranchValue!, model, method),
            conditional = Edge(block.ConditionalSuccessor, regions),
            fallthrough = Edge(block.FallThroughSuccessor, regions)
        };
    }

    // CFG lowers the statement into a value plus a terminal edge. Never
    // attach a statement to an arm of a split expression or a rethrow.
    static IOperation? ExplicitExit(BasicBlock block, SemanticModel model)
    {
        if (block.BranchValue is not { Syntax: ExpressionSyntax value } ||
            block.BranchValue is IFlowCaptureReferenceOperation ||
            value is ConditionalExpressionSyntax or SwitchExpressionSyntax) return null;
        while (value.Parent is ParenthesizedExpressionSyntax parent) value = parent;
        return (block.FallThroughSuccessor?.Semantics, value.Parent) switch {
            (ControlFlowBranchSemantics.Return, ReturnStatementSyntax statement)
                => model.GetOperation(statement) as IReturnOperation,
            (ControlFlowBranchSemantics.Throw, ThrowStatementSyntax statement)
                => model.GetOperation(statement) as IThrowOperation,
            _ => null
        };
    }

    object Condition(IOperation condition, SemanticModel model, MethodDeclarationSyntax method)
    {
        bool invert = false;
        while (condition is IUnaryOperation { OperatorKind: UnaryOperatorKind.Not, OperatorMethod: null,
                                             Type.SpecialType: SpecialType.System_Boolean } unary)
        {
            condition = unary.Operand;
            invert = !invert;
        }
        var source = condition is IInvocationOperation { TargetMethod.Name: "Contains" } contains
            ? CollectionSource.Describe(model, method, contains) : null;
        return Fact(condition, invert, source);
    }

    object Fact(IOperation operation, bool invert = false, object? source = null)
    {
        var syntax = operation.Syntax;
        var invocation = operation as IInvocationOperation;
        var target = invocation?.TargetMethod;
        var ancestors = syntax.AncestorsAndSelf();
        var loop = ancestors.FirstOrDefault(n =>
            n is CommonForEachStatementSyntax or WhileStatementSyntax or ForStatementSyntax or DoStatementSyntax);
        var handler = ancestors.FirstOrDefault(n => n is CatchClauseSyntax or FinallyClauseSyntax or TryStatementSyntax);
        SyntaxToken? name = operation switch {
            IReturnOperation { Syntax: ReturnStatementSyntax statement } => statement.ReturnKeyword,
            IThrowOperation { Syntax: ThrowStatementSyntax statement } => statement.ThrowKeyword,
            IInvocationOperation { IsImplicit: false, Syntax: InvocationExpressionSyntax call } => call.Expression switch {
                SimpleNameSyntax simple => simple.Identifier,
                MemberAccessExpressionSyntax member => member.Name.Identifier,
                MemberBindingExpressionSyntax binding => binding.Name.Identifier,
                _ => null
            },
            _ => null
        };
        return new {
            kind = operation.Kind.ToString(), name = target?.Name ?? name?.ValueText, span = Bounds(syntax.Span),
            name_span = name is null ? null : Bounds(name.Value.Span),
            symbol = target?.ToDisplayString(), symbol_id = target is null ? null : callableId(target),
            @implicit = operation.IsImplicit, loop_span = loop == null ? null : Bounds(loop.Span),
            loop_kind = loop?.Kind().ToString(),
            loop_header = loop switch {
                CommonForEachStatementSyntax => target?.Name == "MoveNext" && operation.IsImplicit,
                WhileStatementSyntax w => w.Condition.Span.Contains(syntax.Span),
                _ => false
            },
            handler = handler switch {
                null => null,
                FinallyClauseSyntax or TryStatementSyntax { Finally: not null } => "finally",
                _ => "exception"
            },
            invert, source
        };
    }

    static int[] Bounds(TextSpan span) => [span.Start, span.End];
}
