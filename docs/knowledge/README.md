# Knowledge map

[Vision](vision.md) owns scope, Tom's rulings, direction and authority. [Architecture](architecture.md) owns the lean storage design, the standalone `barge-containers` crate, safety model, concepts, layout, library surface, space policy, CLI, testing, and boundaries with Oxide and Effigy. [Resources](resources.md) owns the resource classes, layout manifest, bindings (including workflow blocks) and doctor. [Machines](machines.md) owns machine control: the daemon and protocol. [App](app.md) owns the Barge desktop app: form, scope, architecture and build order. [Containers](containers.md) owns stack leases and cleanup. [Gateway](gateway.md) owns DNS, proxying, route ownership and the gateway host, client and privileged setup. See the [install guide](../install-gateway.md) for operator commands. [Runs](runs.md) owns platform resolution and run evidence. [Questions](questions.md) owns design decisions.

Contracts:

- [Consumption](contracts/consumption.md) owns the exact-revision dependency path and the CLI JSON contract consumers check.
- [Quality](contracts/quality.md) owns the code-quality rubric, the per-change gate and sweeps.
- [Surface](contracts/surface.md) owns the four-area product map, CLI wording rules and the surface gate.

There are no other contracts. A fact belongs to the file that owns it; link to
it rather than restating it.
