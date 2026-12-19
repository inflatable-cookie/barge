The native-run isolation probe's write check now uses `true` instead of the
POSIX special built-in `:`, whose failed redirection ended the shell under
`bash --posix` and refused every native run on such hosts; the probe script
gains systemd-free shell coverage, and prerequisite unit names no longer
collide between parallel tests.
