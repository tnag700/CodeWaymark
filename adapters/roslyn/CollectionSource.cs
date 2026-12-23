using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Operations;

// This is deliberately a small, closed model of a membership check.
// Unknown receiver identity, a possible escape or another equality relation
// prevents a collection claim, but the control-flow evidence remains valid.
static class CollectionSource
{
    static bool Same(ISymbol? a, ISymbol? b) => SymbolEqualityComparer.Default.Equals(a, b);

    public static object Describe(SemanticModel model, MethodDeclarationSyntax method, IInvocationOperation predicate)
    {
        if (predicate.Syntax is not InvocationExpressionSyntax {
                Expression: MemberAccessExpressionSyntax { Expression: IdentifierNameSyntax receiver },
                ArgumentList.Arguments: [var argument] } ||
            !FrameworkType(model, predicate.TargetMethod.ContainingType, "System.Collections.Generic.HashSet`1") ||
            model.GetSymbolInfo(receiver).Symbol is not { } set || set is not (ILocalSymbol or IParameterSymbol))
            return Gap("unknown_receiver");
        if (!IsStable(model, method, set, receiver)) return Gap("possible_mutation");
        if (receiver.Ancestors().OfType<ForEachStatementSyntax>().FirstOrDefault() is not {
                Expression: IdentifierNameSyntax inputItems } cycle ||
            CurrentKey(model, cycle, argument.Expression) is not { } key) return Gap("unknown_key");

        object Source(SyntaxNode origin, string comparer, string[] steps, string? filter = null, string? projection = null) =>
            new {
                status = "ok", receiver = set.Name, receiver_span = Bounds(receiver), key,
                key_span = Bounds(argument.Expression), items = inputItems.Identifier.ValueText,
                source = origin.ToString(), source_span = Bounds(origin), comparer, steps, filter, projection
            };
        if (set is IParameterSymbol parameter)
        {
            if (parameter.RefKind != RefKind.None) return Gap("possible_mutation");
            // The caller supplies the set and hence its equality relation.
            return Source(receiver, "provided", ["Contains"]);
        }
        var declaration = set.DeclaringSyntaxReferences.SingleOrDefault()?.GetSyntax();
        if (declaration is not VariableDeclaratorSyntax { Initializer.Value: InvocationExpressionSyntax init })
            return Gap("unknown_initializer");
        if (!EnumerableCall(model, init, "ToHashSet", out var select) || init.ArgumentList.Arguments.Count != 0)
            return Gap("unsupported_comparer");
        if (select is not InvocationExpressionSyntax project ||
            !EnumerableCall(model, project, "Select", out var where) ||
            where is not InvocationExpressionSyntax filter ||
            !EnumerableCall(model, filter, "Where", out var input) ||
            input is not IdentifierNameSyntax || model.GetSymbolInfo(input).Symbol is not (ILocalSymbol or IParameterSymbol))
            return Gap("unknown_source");

        if (Selector(model, project) is not { Expression: IdentifierNameSyntax selector } projection ||
            Selector(model, filter) is not { Expression: MemberAccessExpressionSyntax {
                Expression: IdentifierNameSyntax predicateInput } member } check ||
            model.GetSymbolInfo(check).Symbol is not IPropertySymbol { Name: "HasValue",
                ContainingType.OriginalDefinition.SpecialType: SpecialType.System_Nullable_T } ||
            !Same(model.GetSymbolInfo(projection).Symbol, model.GetSymbolInfo(member).Symbol))
            return Gap("unknown_projection");
        return Source(input, "default", ["Where", "Select", "ToHashSet", "Contains"],
            $"{predicateInput}.{member.Name}.HasValue", $"{selector}.{projection.Name}");
    }

    static string? CurrentKey(SemanticModel model, ForEachStatementSyntax cycle, ExpressionSyntax key)
    {
        var binding = model.GetDeclaredSymbol(cycle);
        return key switch {
            IdentifierNameSyntax id when Same(model.GetSymbolInfo(id).Symbol, binding) => id.Identifier.ValueText,
            MemberAccessExpressionSyntax { Expression: IdentifierNameSyntax id } member
                when Same(model.GetSymbolInfo(id).Symbol, binding) &&
                     model.GetSymbolInfo(member).Symbol is IFieldSymbol or IPropertySymbol
                => $"{id.Identifier.ValueText}.{member.Name.Identifier.ValueText}",
            _ => null
        };
    }

    static bool IsStable(SemanticModel model, MethodDeclarationSyntax method, ISymbol set, SyntaxNode receiver)
    {
        foreach (var name in method.DescendantNodes().OfType<IdentifierNameSyntax>())
        {
            if (name == receiver || name.Identifier.ValueText != set.Name) continue;
            if (Same(model.GetSymbolInfo(name).Symbol, set)) return false;
        }
        return true;
    }

    static bool FrameworkType(SemanticModel model, INamedTypeSymbol type, string name) =>
        type.Locations.All(l => l.IsInMetadata) && Same(type.OriginalDefinition, model.Compilation.GetTypeByMetadataName(name));

    static bool EnumerableCall(SemanticModel model, InvocationExpressionSyntax call, string method,
        out ExpressionSyntax? input)
    {
        input = (call.Expression as MemberAccessExpressionSyntax)?.Expression;
        return input != null && model.GetSymbolInfo(call).Symbol is IMethodSymbol { ReducedFrom: { } function }
            && function.Name == method &&
            FrameworkType(model, function.ContainingType, "System.Linq.Enumerable");
    }

    static MemberAccessExpressionSyntax? Selector(SemanticModel model, InvocationExpressionSyntax call)
    {
        if (call.ArgumentList.Arguments is not [{ Expression: SimpleLambdaExpressionSyntax {
            Parameter: var parameter, Body: MemberAccessExpressionSyntax member } }]) return null;
        var root = member;
        while (root.Expression is MemberAccessExpressionSyntax access) root = access;
        return root.Expression is IdentifierNameSyntax name &&
            Same(model.GetSymbolInfo(name).Symbol, model.GetDeclaredSymbol(parameter)) ? member : null;
    }

    static int[] Bounds(SyntaxNode syntax) => [syntax.SpanStart, syntax.Span.End];
    static object Gap(string reason) => new { status = "semantic_gap", reason };
}
