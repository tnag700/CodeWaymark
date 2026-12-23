//! Recognize Roslyn's synchronous foreach cleanup on an otherwise excluded path.
//! A user finally or an unknown lowering still blocks the proof.
//! The adapter omits the receiver. Match the implicit operations by source
//! span, loop and region structure, without claiming receiver identity.
use super::{Block, Edge, Graph, Id, Operation};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Region {
    id: Id,
    parent: Option<Id>,
    kind: String,
    first: Id,
    last: Id,
}

impl Graph<'_> {
    fn region(&self, id: Id, kind: &str) -> Option<&Region> {
        // MethodGraph emits regions in ID order. Fail closed if that changes.
        let region = self.regions.get(id as usize)?;
        (region.id == id && region.kind == kind).then_some(region)
    }

    pub(super) fn enumerator_disposal(&self, id: Id, from: Id) -> bool {
        self.cleanup(id, from).is_some()
    }

    fn cleanup(&self, id: Id, from: Id) -> Option<()> {
        let cleanup = self.region(id, "Finally")?;
        let pair = self.region(cleanup.parent?, "TryAndFinally")?;
        let head = self.block(pair.first).ok()?;
        let body = self.region(head.region?, "Try")?;
        if body.parent != Some(pair.id)
            || body.first != pair.first
            || body.last.checked_add(1)? != cleanup.first
            || cleanup.last != pair.last
            || !(body.first..=body.last).contains(&from)
        {
            return None;
        }
        let step = head.condition.as_ref()?;
        if !step.implicit
            || !step.loop_header
            || step.name.as_deref() != Some("MoveNext")
            || step.kind.as_deref() != Some("Invocation")
            || step.loop_span.is_none()
            || step.loop_kind.as_deref() != Some("ForEachStatement")
            || step.handler.is_some()
        {
            return None;
        }
        let block = |index| {
            let b = self.block(index).ok()?;
            (b.kind == "Block" && b.region == Some(id) && index != self.action).then_some(b)
        };
        let last = block(cleanup.last)?;
        if !terminal(last) {
            return None;
        }
        match cleanup.last.checked_sub(cleanup.first)? {
            0 => dispose(last, step),
            2 => {
                let check = block(cleanup.first)?;
                let call = block(cleanup.first + 1)?;
                if !last.operations.is_empty()
                    || !null_check(check, step, call.id, last.id)
                    || !regular(&call.fallthrough, last.id)
                {
                    return None;
                }
                dispose(call, step)
            }
            _ => None,
        }
    }
}

fn terminal(block: &Block) -> bool {
    block.conditional.is_none()
        && block.condition.is_none()
        && block.fallthrough.as_ref().is_some_and(|edge| {
            edge.kind == "StructuredExceptionHandling"
                && edge.to.is_none()
                && edge.finally.is_empty()
        })
}

fn regular(edge: &Option<Edge>, to: Id) -> bool {
    edge.as_ref()
        .is_some_and(|e| e.kind == "Regular" && e.to == Some(to) && e.finally.is_empty())
}

fn generated(op: &Operation, step: &Operation) -> bool {
    op.implicit
        && op.handler.is_none()
        && op.loop_span == step.loop_span
        && op.loop_kind == step.loop_kind
        && op.span == step.span
}

fn dispose(block: &Block, step: &Operation) -> Option<()> {
    let [op] = block.operations.as_slice() else {
        return None;
    };
    (block.condition.is_none()
        && block.conditional.is_none()
        && generated(op, step)
        && op.kind.as_deref() == Some("Invocation")
        && op.name.as_deref() == Some("Dispose")
        && op.symbol.as_deref() == Some("System.IDisposable.Dispose()")
        && op.symbol_id.as_deref() == Some("System.Private.CoreLib:M:System.IDisposable.Dispose"))
    .then_some(())
}

fn null_check(block: &Block, step: &Operation, call: Id, end: Id) -> bool {
    // Roslyn may first capture a conversion to IDisposable. An enumerator
    // that implements it directly can be tested without that conversion.
    let test = match block.operations.as_slice() {
        [test] => test,
        [capture, test]
            if generated(capture, step) && capture.kind.as_deref() == Some("FlowCapture") =>
        {
            test
        }
        _ => return false,
    };
    let is_null = |op: &Operation| generated(op, step) && op.kind.as_deref() == Some("IsNull");
    is_null(test)
        && block.condition.as_ref().is_some_and(is_null)
        && block.polarity() == Ok(true)
        && regular(&block.conditional, end)
        && regular(&block.fallthrough, call)
}
