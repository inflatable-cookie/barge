Linux native runs now use systemd unit isolation by default in both managed
and workstation modes. Set `runs.isolation` to `none` to opt out; macOS remains
unchanged. Isolation refusals include the opt-out setting.
