Publish the container tests' fake programs from a short-lived child that has already exited when they run, so another test thread's fork can no longer make a test's own `exec` fail with `ETXTBSY`.
