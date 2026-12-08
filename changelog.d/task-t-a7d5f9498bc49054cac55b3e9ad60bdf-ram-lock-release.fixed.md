Releasing a RAM volume lock unlocks its descriptor explicitly instead of
merely closing it, so a child a parallel test spawned can no longer keep the
volume "busy" past the release; eject then reports the held root as expected.
