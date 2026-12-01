Remote runs retry no-response Syncing requests through the wake window and
preserve upload IDs on replay. Connect accepts awake answers from in-flight
probes after the deadline; Syncing retries still require an in-window answer.
