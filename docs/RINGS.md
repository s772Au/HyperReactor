# Ring profiles and their limits

[Design principles](PHILOSOPHY.md) · [中文](DESIGN-COMPASS.md) · [Configuration reference](CONFIG.md)

A Ring describes responsibility. The grant graph, allowed outputs, available handlers and current state determine whether a particular operation may succeed.

| Role | Intended decision | Current boundary |
| --- | --- | --- |
| Ring 2 · `reactor` | Choose a prepared action or abstain. Prefer a macro-only worker for new, time-critical loops. | `execution: "normal"` supports existing bound symbols and other protocols. The explicit `macro_only` profile removes management tools and limits the symbol menu to eligible macros. The separate explicit `macro_selector` profile is a Ring 2 Functions round whose only tool is `run {"op":"<id>@<version>"}`, refreshed from the output.macros allowlist and live use grants; it has no tg or other tools and preserves the same fail-closed policy. Every other parsed tool intent (direct actions, tg/signal, edit/sql, view/trace, define and the rest) is explicitly refused at the Host intent gate with an error tool receipt and zero device, archive or macro effect, even when grants are present. |
| Ring 1 · `supervisor` | Monitor a local workflow, adjust policy and delegate bounded work. | The default management vocabulary is limited. The explicit `management` option enables broader grammar where authorized. |
| Ring 0 · `system` | Define and reorganize the full workflow, allocate resources and review results. | Full design vocabulary does not confer automatic permission to read private history or perform an effect. |

The [local blue-button test](../kernel/tests/fixtures/chrome.rs) uses a **static symbol**. It demonstrates streaming execution. The [autonomy tests](../kernel/tests/ring_autonomy.rs) separately exercise versioned macro publication and the macro-only profile. In that profile a character must correspond to an approved binding and a live use grant. Steps still run within the caller's rights and the macro's declared scope.

## A review exercise

Suppose a planner grants a worker permission to run macro A. The worker requests A, but its use grant is withdrawn before the effect can be committed. The important observations are what the request exposed, which version the worker selected, whether the final check denied the effect, and what the audit record says. Testing just the menu cannot answer all four.

The proposed division of context policies by Ring is a design direction. The current runtime has cache points, context selection and rewind-related fields. Automatic provider-specific optimization and large-scale Super Agent coordination need separate evidence.
