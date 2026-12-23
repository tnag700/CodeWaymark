using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.FlowAnalysis;
using Microsoft.CodeAnalysis.Operations;

// Coordinates belong to the original source. "awaited" applies to this
// particular call inside the callback, "task_awaited" to Task.Run itself.
record Callback(string owner, int declaration, int[] span, int line, int column, int site,
    string kind = "unresolved", string executor = "", string invoke_file = "", int invoke_line = 0,
    bool task_awaited = false, bool awaited = false);

sealed class CallbackAnalysis(SemanticModel model, SourceMap map,
    Func<Location, int> line, Func<SyntaxNode, HashSet<string>> writes)
{
    // Both caches are local to one analyzed syntax tree and compilation.
    readonly Dictionary<AnonymousFunctionExpressionSyntax, Callback> sites = [];
    readonly Dictionary<ISymbol, Location?> invocations = new(SymbolEqualityComparer.Default);

    public Callback Describe(AnonymousFunctionExpressionSyntax lambda, SyntaxNode node)
    {
        if (!sites.TryGetValue(lambda, out var site)) sites[lambda] = site = Bind(lambda);
        return node is InvocationExpressionSyntax && Awaited(node) ? site with { awaited = true } : site;
    }

    static SyntaxNode UnwrapParent(SyntaxNode node)
    {
        while (node.Parent is ParenthesizedExpressionSyntax parens) node = parens;
        return node;
    }

    bool RuntimeMethod(IMethodSymbol method) =>
        method.ContainingType?.ContainingNamespace.ToDisplayString() == "System.Threading.Tasks" &&
        SymbolEqualityComparer.Default.Equals(method.ContainingAssembly,
            model.Compilation.GetSpecialType(SpecialType.System_Object).ContainingAssembly);

    bool Awaited(SyntaxNode node)
    {
        var expression = UnwrapParent(node);
        if (expression.Parent is AwaitExpressionSyntax) return true;
        // Only a framework ConfigureAwait preserves the receiver's operation.
        // An arbitrary extension or instance method can return a different task.
        return expression.Parent is MemberAccessExpressionSyntax { Parent: InvocationExpressionSyntax call } access &&
            access.Expression == expression && UnwrapParent(call).Parent is AwaitExpressionSyntax &&
            model.GetSymbolInfo(call).Symbol is IMethodSymbol
                { Name: "ConfigureAwait", MethodKind: MethodKind.Ordinary, IsStatic: false,
                  ContainingType.Name: "Task" or "ValueTask" } method && RuntimeMethod(method);
    }

    Callback Bind(AnonymousFunctionExpressionSyntax lambda)
    {
        var nested = false;
        SyntaxToken owner = default;
        foreach (var ancestor in lambda.Ancestors())
        {
            if (ancestor is AnonymousFunctionExpressionSyntax) nested = true;
            owner = ancestor switch
            {
                MethodDeclarationSyntax m => m.Identifier,
                LocalFunctionStatementSyntax l => l.Identifier,
                ConstructorDeclarationSyntax c => c.Identifier,
                PropertyDeclarationSyntax p => p.Identifier,
                _ => default
            };
            if (owner.RawKind != 0) break;
        }
        var row = model.SyntaxTree.GetText().Lines.GetLineFromPosition(lambda.SpanStart);
        var first = map.Original(lambda.SpanStart);
        var start = map.Line(row.LineNumber);
        var site = new Callback(owner.RawKind == 0 ? "<module>" : owner.ValueText,
            owner.RawKind == 0 ? 0 : line(owner.GetLocation()), [first, map.Original(lambda.Span.End)],
            start, first - map.Original(row.Start) + 1, start);
        if (nested || site.declaration == 0 || lambda.ContainsDiagnostics ||
            UnwrapParent(lambda).Parent is not ArgumentSyntax { Parent.Parent: InvocationExpressionSyntax call } arg ||
            model.GetOperation(arg) is not IArgumentOperation { Parameter: { Type.TypeKind: TypeKind.Delegate } param } ||
            model.GetOperation(call) is not IInvocationOperation op)
            return site;

        var method = op.TargetMethod;
        site = site with { site = line(call.GetLocation()), executor = $"{method.ContainingType?.Name}.{method.Name}" };
        if (method is { Name: "Run", IsStatic: true, ContainingType.Name: "Task" } && RuntimeMethod(method))
            return site with { kind = "task_run", task_awaited = Awaited(call) };

        if (method is not { MethodKind: MethodKind.Ordinary, IsAbstract: false, IsVirtual: false, IsOverride: false }
            || method.OriginalDefinition.DeclaringSyntaxReferences is not [{ } syntax]) return site;
        site = site with { invoke_file = syntax.SyntaxTree.FilePath };
        var parameter = method.OriginalDefinition.Parameters[param.Ordinal];
        if (!invocations.TryGetValue(parameter, out var location))
            invocations[parameter] = location = DirectInvocation(syntax, parameter);
        return location == null ? site : site with { kind = "invoked_parameter", invoke_line = line(location) };
    }

    Location? DirectInvocation(SyntaxReference syntax, IParameterSymbol parameter)
    {
        if (syntax.GetSyntax() is not MethodDeclarationSyntax method || method.ContainsDiagnostics ||
            !method.DescendantNodes().OfType<IdentifierNameSyntax>().Any(id => id.Identifier.ValueText == parameter.Name)
            || method.DescendantNodes().OfType<YieldStatementSyntax>().Any() || writes(method).Contains(parameter.Name))
            return null;
        var target = model.Compilation.GetSemanticModel(syntax.SyntaxTree);
        if (target.GetOperation(method) is not IMethodBodyOperation body ||
            (body.BlockBody == null && body.ExpressionBody == null)) return null;

        // A stored delegate, deferred LINQ selector, nested local function or
        // callback on an unreachable branch is not a direct invocation.
        Location? found = null;
        foreach (var block in ControlFlowGraph.Create(body).Blocks)
        {
            if (!block.IsReachable) continue;
            IEnumerable<IOperation> roots = block.Operations;
            if (block.BranchValue != null) roots = roots.Append(block.BranchValue);
            foreach (var op in roots.SelectMany(r => r.DescendantsAndSelf()))
            {
                if (op is not IInvocationOperation { TargetMethod.MethodKind: MethodKind.DelegateInvoke,
                    Instance: IParameterReferenceOperation reference } ||
                    !SymbolEqualityComparer.Default.Equals(reference.Parameter, parameter)) continue;
                if (found != null) return null;
                found = op.Syntax.GetLocation();
            }
        }
        return found;
    }
}
