"""Descriptive summaries; no significance or quality claims from efficiency alone."""

from __future__ import annotations

import csv
import json
from pathlib import Path
import statistics


METRICS = (
    "quality_score",
    "correctness_score",
    "prompt_tokens",
    "completion_tokens",
    "reasoning_tokens",
    "cached_tokens",
    "total_tokens",
    "execution_seconds",
    "tool_output_bytes",
    "native_tool_calls",
    "mcp_tool_calls",
    "failed_tool_calls",
    "invalid_tool_arguments",
    "tool_retries",
    "task_component_score",
    "task_relationship_score",
    "task_quality_score",
    "task_error_count",
    "incidental_error_count",
    "unsupported_symbol_count",
    "evidence_component_recall",
    "evidence_anchor_recall",
    "evidence_component_matched",
    "evidence_component_count",
    "evidence_anchor_matched",
    "evidence_anchor_count",
    "tool_calls",
    "exact_redundant_successful_calls",
    "native_fallback_calls",
)


def describe(values):
    values = [v for v in values if v is not None]
    return {
        "n": len(values),
        "mean": statistics.mean(values) if values else None,
        "median": statistics.median(values) if values else None,
        "stdev": statistics.stdev(values) if len(values) > 1 else None,
        "min": min(values) if values else None,
        "max": max(values) if values else None,
    }


def total(rows, key):
    values = [r.get(key) for r in rows]
    return sum(values) if values and all(v is not None for v in values) else None


def summaries(rows):
    result = {}
    for arm in "ABC":
        group = [r for r in rows if r["configuration"] == arm]
        successful = [r for r in group if r.get("task_success") is True]
        task_successful = [r for r in group if r.get("task_quality_success") is True]
        # A run that exhausted the iteration budget answered under a forced
        # synthesis turn. Conditioning on convergence keeps "the agent stopped
        # by itself" separate from "the harness cut it off", so a change that
        # only shortens looping cannot masquerade as a quality gain.
        converged = [
            r
            for r in group
            if r.get("termination_kind") == "natural" and r.get("status") == "completed"
        ]
        exhausted = sum(r.get("termination_kind") == "budget_synthesis" for r in group)
        calls = total(group, "tool_calls")
        failures = total(group, "failed_tool_calls")
        result[arm] = {
            "runs": len(group),
            "completed": sum(r["status"] == "completed" for r in group),
            "reviewed_successes": len(successful),
            "task_oriented_successes": len(task_successful),
            "converged_runs": len(converged),
            "budget_exhausted_runs": exhausted,
            "budget_exhaustion_rate": exhausted / len(group) if group else None,
            "termination_counts": {
                kind: sum(r.get("termination_kind") == kind for r in group)
                for kind in ("natural", "budget_synthesis", "unfinished", "unavailable")
            },
            "metrics": {k: describe([r.get(k) for r in group]) for k in METRICS},
            "tool_failure_rate": failures / calls
            if calls and failures is not None
            else None,
            "converged_only": {
                k: describe([r.get(k) for r in converged]) for k in METRICS
            },
            "successful_only": {
                k: describe([r.get(k) for r in successful]) for k in METRICS
            },
            "task_successful_only": {
                k: describe([r.get(k) for r in task_successful]) for k in METRICS
            },
        }
    return result


def write_report(out, manifest, rows, validation, snapshot=None):
    out = Path(out)
    snapshot = Path(snapshot) if snapshot else out / "repository"
    evidence = None
    if rows and snapshot.is_dir():
        from bench.harness.experiments import evidence_anchors

        anchored = sorted({r["task_id"] for r in rows} & set(evidence_anchors.ANCHORS))
        if anchored:
            # Evaluator-side only: anchors never reach a model request, so this
            # is recomputable from a frozen artifact without new inference.
            evidence = evidence_anchors.apply(rows, snapshot, anchored)
    summary = summaries(rows)
    per_task = {
        task: summaries([r for r in rows if r["task_id"] == task])
        for task in sorted({r["task_id"] for r in rows})
    }
    comparisons = {}
    comparisons_converged = {}
    for left, right in (("A", "B"), ("B", "C"), ("A", "C")):
        comparisons[left + "_vs_" + right] = {
            k: {
                stat + "_delta_right_minus_left": summary[right]["metrics"][k][stat]
                - summary[left]["metrics"][k][stat]
                if summary[right]["metrics"][k][stat] is not None
                and summary[left]["metrics"][k][stat] is not None
                else None
                for stat in ("mean", "median")
            }
            for k in METRICS
        }
        comparisons_converged[left + "_vs_" + right] = {
            k: {
                stat + "_delta_right_minus_left": summary[right]["converged_only"][k][
                    stat
                ]
                - summary[left]["converged_only"][k][stat]
                if summary[right]["converged_only"][k][stat] is not None
                and summary[left]["converged_only"][k][stat] is not None
                else None
                for stat in ("mean", "median")
            }
            for k in ("quality_score", "total_tokens", "execution_seconds")
        }
    data = {
        "schema_version": 1,
        "arms": summary,
        "per_task": per_task,
        "comparisons": comparisons,
        "comparisons_converged_only": comparisons_converged,
        "evidence_recall": evidence,
        "smoke_validation": validation,
        "execution_validation": validation,
        "correctness_evaluation": {
            "strict_reviewed": sum(
                r.get("correctness_score") is not None for r in rows
            ),
            "task_reviewed": sum(r.get("task_quality_score") is not None for r in rows),
            "used_as_execution_gate": False,
        },
    }
    (out / "summary.json").write_text(json.dumps(data, indent=2) + "\n")
    (out / "results.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))
    if rows:
        columns = [
            k
            for k in rows[0]
            if k
            not in {
                "tool_events",
                "usage_per_request",
                "response_metadata",
                "final_answer",
                "evidence_details",
            }
        ]
        with (out / "results.csv").open("w", newline="") as handle:
            writer = csv.DictWriter(handle, fieldnames=columns, extrasaction="ignore")
            writer.writeheader()
            writer.writerows(rows)

    def fmt(v):
        return "unavailable" if v is None else f"{v:.3f}"

    lines = [
        "# Navigation skill experiment",
        "",
        f"Phase: {manifest['phase']}. Runs: {len(rows)}.",
        "",
        "## Environment",
        "",
        "```json",
        json.dumps(manifest["environment"], indent=2),
        "```",
        "",
        f"Repository commit: `{manifest['repo']['commit']}`. Model: `{manifest['config']['model']}`.",
        f"Input identity: `{manifest['identity']}`. Order: `{manifest['schedule']}`.",
        "",
        "## Method",
        "",
        "A: native tools; B: native + MCP; C: native + MCP + exact skill text. Fresh conversations and MCP sessions; identical task prompts, sampling, limits, and tracked-file snapshot. Index setup and preflight are excluded from navigation time. Server-provided tool descriptions are present in B and C. No host agent configuration is loaded.",
        "",
        "The legacy score is repository-reference grounding (score grounding-v3): cited files and symbols that resolve to the snapshot, divided by all extracted references, then scaled by a citation floor so that fewer than four distinct grounded citations cannot score 1.0. It does not establish completeness, correct relationships, or task success. Correctness and success stay unavailable until repository-backed manual review. Review rubric: cover every requested component, verify cited files/symbols and relationships, and distinguish inference. Scores: 1 complete/correct, 0.5 partial, 0 incorrect; only 1 with completed execution counts as successful.",
        "",
        "Technical readiness is an execution gate; correctness is a post-execution outcome. Imperfect completed answers remain benchmark observations. Strict success is unchanged. Task-oriented quality, when reviewed under the pinned task-quality-v1 rubric, separately records components, relationships, task errors, incidental errors and unsupported symbols. Historical annotations are not silently replaced.",
        "",
        "Evidence recall is anchored coverage computed from the answer text: a component counts when an anchored file or symbol appears in the answer, so listing a file without explaining it still counts. Relationship direction, correct descriptions and task success remain unreviewed until reviews.json is filled. Anchors are verified against the snapshot before scoring and their module hash is recorded, so a stale anchor fails the report instead of lowering recall silently.",
        "",
        "## Raw summaries",
        "",
        "| Arm | Runs | Completed | Grounding mean / median | Tokens mean / median | Time mean / median (s) | Native / MCP calls | Failed / calls |",
        "|---|---:|---:|---|---|---|---|---|",
    ]
    for arm, info in summary.items():
        m = info["metrics"]
        pair = lambda key: fmt(m[key]["mean"]) + " / " + fmt(m[key]["median"])
        group = [r for r in rows if r["configuration"] == arm]
        lines.append(
            f"| {arm} | {info['runs']} | {info['completed']} | {pair('quality_score')} | {pair('total_tokens')} | {pair('execution_seconds')} | {fmt(total(group, 'native_tool_calls'))} / {fmt(total(group, 'mcp_tool_calls'))} | {fmt(total(group, 'failed_tool_calls'))} / {fmt(total(group, 'tool_calls'))} |"
        )
    lines += [
        "",
        "| Arm | Input mean / median | Output mean / median | Reasoning mean / median | Tool bytes mean | Invalid arguments | Exact retries |",
        "|---|---|---|---|---:|---:|---:|",
    ]
    for arm, info in summary.items():
        m = info["metrics"]
        pair = lambda key: fmt(m[key]["mean"]) + " / " + fmt(m[key]["median"])
        group = [r for r in rows if r["configuration"] == arm]
        lines.append(
            f"| {arm} | {pair('prompt_tokens')} | {pair('completion_tokens')} | {pair('reasoning_tokens')} | {fmt(m['tool_output_bytes']['mean'])} | {fmt(total(group, 'invalid_tool_arguments'))} | {fmt(total(group, 'tool_retries'))} |"
        )
    lines += [
        "",
        "## Convergence (budget-conditioned)",
        "",
        "A run that exhausted the iteration budget answered under a forced synthesis turn. Converged columns include only runs that stopped by themselves, so a change that merely shortens looping cannot pass as a quality gain.",
        "",
        "| Arm | Converged / runs | Budget exhausted | Grounding mean (converged) | Tokens mean (converged) | Seconds mean (converged) |",
        "|---|---:|---:|---|---|---|",
    ]
    for arm, info in summary.items():
        converged_metrics = info["converged_only"]
        lines.append(
            f"| {arm} | {info['converged_runs']} / {info['runs']} | {info['budget_exhausted_runs']} ({fmt(info['budget_exhaustion_rate'])}) | "
            f"{fmt(converged_metrics['quality_score']['mean'])} | {fmt(converged_metrics['total_tokens']['mean'])} | "
            f"{fmt(converged_metrics['execution_seconds']['mean'])} |"
        )
    lines += [
        "",
        "## Evidence recall (evaluator-side anchors)",
        "",
        "Each component is a preregistered set of exact repository facts, verified against the snapshot before scoring. A row counts a component when the answer references at least one of its anchored files or symbols. This measures coverage of required parts, which reference precision cannot show; it does not measure correctness, whether a component was described rather than named, or the direction of any relationship. Components that objective anchors cannot capture stay review-only and are excluded from these denominators; each row records them in `evidence_review_only`.",
        "",
        "| Arm | Components covered / preregistered | Anchor recall | Components covered (converged only) |",
        "|---|---|---|---|",
    ]
    for arm, info in summary.items():
        m = info["metrics"]
        c = info["converged_only"]
        lines.append(
            f"| {arm} | {fmt(m['evidence_component_matched']['mean'])} / {fmt(m['evidence_component_count']['mean'])} | "
            f"{fmt(m['evidence_anchor_recall']['mean'])} | {fmt(c['evidence_component_matched']['mean'])} |"
        )
    if evidence:
        lines += [
            "",
            f"Anchors `{evidence['version']}` (module sha256 `{evidence['module_sha256'][:16]}`): "
            f"{evidence['files_checked']} file and {evidence['symbols_checked']} symbol anchors verified against the snapshot.",
        ]
    index_path = out / "index_setup.json"
    if index_path.exists():
        index = json.loads(index_path.read_text())
        lines += [
            "",
            f"Cold MCP setup including indexing/embedding readiness: {fmt(index.get('cold_setup_seconds'))} seconds (excluded from navigation). Full readiness/version metadata is in index_setup.json.",
        ]
        guidance = index.get("tool_guidance")
        if guidance and guidance.get("verified"):
            lines += [
                "",
                f"Tool guidance `{guidance['declared']}` was verified before the first run: "
                f"get_index_stats {'attached' if guidance['steering_observed'] else 'omitted'} its steering field.",
            ]
    lines += [
        "",
        "## Comparisons",
        "",
        "Positive deltas mean the right arm is larger; lower tokens/time are not benefits unless correctness is maintained.",
        "",
        "| Comparison | Grounding mean delta | Total tokens mean delta | Time mean delta (s) |",
        "|---|---:|---:|---:|",
    ]
    for comparison, values in comparisons.items():
        lines.append(
            "| "
            + comparison
            + " | "
            + " | ".join(
                fmt(values[k]["mean_delta_right_minus_left"])
                for k in ("quality_score", "total_tokens", "execution_seconds")
            )
            + " |"
        )
    lines += [
        "",
        "## Per-task results",
        "",
        "| Task | Arm | Run | Status | Grounding | Correctness | Tokens | Seconds |",
        "|---|---|---:|---|---:|---|---|---:|",
    ]
    for r in rows:
        lines.append(
            f"| {r['task_id']} | {r['configuration']} | {r['run_number']} | {r['status']} | {fmt(r['quality_score'])} | {fmt(r['correctness_score'])} | {fmt(r['total_tokens'])} | {fmt(r['execution_seconds'])} |"
        )
    lines += [
        "",
        "## Task-oriented quality (independent review)",
        "",
        "| Task | Arm | Components | Relationships | Task quality | Task errors | Incidental errors | Unsupported symbols | Completion |",
        "|---|---|---:|---:|---:|---:|---:|---:|---|",
    ]
    for r in rows:
        lines.append(
            f"| {r['task_id']} | {r['configuration']} | "
            + " | ".join(
                fmt(r.get(k))
                for k in (
                    "task_component_score",
                    "task_relationship_score",
                    "task_quality_score",
                    "task_error_count",
                    "incidental_error_count",
                    "unsupported_symbol_count",
                )
            )
            + f" | {r.get('termination_kind', 'unavailable')} |"
        )
    lines += [
        "",
        "## Validation and limitations",
        "",
        "```json",
        json.dumps(validation, indent=2),
        "```",
        "",
        "Usage is cumulative provider-reported input/output across every model request, including repeated history. Reasoning tokens, if reported, are an output subset and are never added again to total. Missing fields propagate to null. Tool responses are measured as UTF-8 bytes, not estimated tokens. Provider cached-token fields are retained per request and summarised cumulatively when every request reports them; arms run back-to-back on identical prompts can otherwise differ through provider prompt caching rather than navigation behavior.",
        "",
        "Exact repeated successful calls and exact retries after failure are mechanical proxies. Semantic redundancy, appropriate selection, unnecessary MCP calls and quality require manual review; unavailable values are null. Native fallbacks count native calls after the first MCP call; initial native use is recorded separately by total native count.",
        "",
        "Pilot tasks are fixed in pilot_tasks and full runs use the configured task list; both are admitted by the same technical smoke and audited on the wire. Neither suite establishes hypothetical change-impact accuracy. The native baseline is the existing harness's three read/search/list tools, not a full coding CLI. Skill loading is explicit system-prompt injection, not CLI auto-discovery. Snapshots omit agent configuration and Git history, and reject escaping/broken symlinks; diff analysis is not evaluated.",
        "",
        "The provider is a hosted endpoint, so engine version, quantization and hardware are provider-managed and not observable from the API. The model listing is sampled before/after each run, which detects a changed or withdrawn model but cannot detect an operator-side deployment change. No model is downloaded and no inference settings are changed.",
        "",
        f"Strict-success and task-success efficiency are separate in summary.json, with n/mean/median/sample standard deviation/min/max. Across-task variation is not repeated-run variation: this artifact ran {manifest.get('repetitions', 1)} attempt(s) per task and arm, and no significance claim is made from these ranges.",
        "",
        "## Reproduce",
        "",
        "See bench/harness/experiments/README.md. All machine-readable inputs are pinned in run_manifest.json; requests contain no provider retries. Run smoke, review answers against the snapshot, enter reviews.json, re-report, then explicitly invoke full with --validated-smoke --capture-traces. Artifacts and answers are local and must not be committed.",
        "",
        "## Conclusion",
        "",
        "This report describes observed execution and grounding. Effectiveness remains undetermined until correctness review and repeated runs are complete.",
        "",
    ]
    (out / "report.md").write_text("\n".join(lines))
