import { Code, ConnectError } from "@connectrpc/connect";
import { structuredPatch, type StructuredPatch } from "diff";
import {
  ChangeState,
  ChangeReviewDecision,
} from "@/gen/cluster/forge/v1/change_pb";

export function changeStateLabel(state: ChangeState) {
  switch (state) {
    case ChangeState.OPEN:
      return "Open";
    case ChangeState.LANDED:
      return "Merged";
    case ChangeState.CLOSED:
      return "Closed";
    default:
      return "Unknown";
  }
}

export function reviewDecisionLabel(decision: ChangeReviewDecision) {
  switch (decision) {
    case ChangeReviewDecision.APPROVE:
      return "Approved";
    case ChangeReviewDecision.REQUEST_CHANGES:
      return "Requested changes";
    case ChangeReviewDecision.COMMENT:
      return "Commented";
    default:
      return "Unknown review";
  }
}

export function textPatch(
  oldBytes: Uint8Array,
  newBytes: Uint8Array,
): { kind: "text"; patch: StructuredPatch; oldText: string; newText: string } | { kind: "binary" | "complex" } {
  if (oldBytes.includes(0) || newBytes.includes(0)) return { kind: "binary" };
  let oldText: string;
  let newText: string;
  try {
    const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
    oldText = decoder.decode(oldBytes);
    newText = decoder.decode(newBytes);
  } catch {
    return { kind: "binary" };
  }
  const patch = structuredPatch(
    "base",
    "head",
    oldText,
    newText,
    undefined,
    undefined,
    { context: 3, maxEditLength: 2_000, timeout: 100 },
  );
  return patch ? { kind: "text", patch, oldText, newText } : { kind: "complex" };
}

export function countChanges(patch: StructuredPatch) {
  let additions = 0;
  let deletions = 0;
  for (const hunk of patch.hunks)
    for (const line of hunk.lines) {
      if (line.startsWith("+")) additions++;
      else if (line.startsWith("-")) deletions++;
    }
  return { additions, deletions };
}

export function parseChangeNumber(value: string | undefined) {
  if (!value || !/^[1-9][0-9]{0,19}$/.test(value)) return undefined;
  const number = BigInt(value);
  return number <= 18_446_744_073_709_551_615n ? number : undefined;
}

/** Safe landing failures from the Forge control-plane contract. */
export function mergeFailure(error: unknown): string {
  const status = ConnectError.from(error);
  if (status.code === Code.PermissionDenied)
    return "You need write access to merge this pull request.";
  if (status.code === Code.Unauthenticated)
    return "Sign in again before merging this pull request.";
  if (status.code === Code.NotFound)
    return "This pull request is no longer available.";
  if (status.code === Code.FailedPrecondition) {
    switch (status.rawMessage) {
      case "change revision is stale":
        return "This revision is stale. Refresh and review the current revision before merging.";
      case "protected ref requires more current unblocked approvals":
        return "The protected branch needs more current approvals before merging.";
      case "change dependencies must land first":
        return "Merge this pull request's dependencies first.";
      case "every required review slice must have a current approval":
        return "Every required review slice needs a current approval.";
      case "review-slice composition is stale":
        return "Review slices changed. Refresh and review them before merging.";
      case "a review slice cannot land independently":
        return "This review slice merges with its parent pull request.";
      case "change does not target the repository default branch":
        return "This pull request must target the repository's default branch.";
      case "change is not open":
        return "This pull request is no longer open. Refresh to see its current state.";
      case "branches conflict or have no common ancestor; resolve locally and push a new revision":
        return "Resolve conflicts locally, push the updated branch, then review the new revision before merging.";
      case "change head does not contain every review slice":
        return "The head must include every review slice before merging.";
      case "idempotency key was already used with different input":
        return "This merge retry does not match its original revision. Refresh before trying again.";
      default:
        return "This pull request cannot merge yet. Refresh and check its revision, dependencies and approvals.";
    }
  }
  return "The merge could not be confirmed. Retry the same revision after the connection recovers.";
}
