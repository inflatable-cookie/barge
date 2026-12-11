Machine, display and container lease holds, the account, area and
maintenance locks, and the maintenance and trash deletion guards now unlock
explicitly on release instead of merely closing their descriptor, and lock
files open close-on-exec, so a descriptor a parallel thread's fork inherited
cannot keep a released lease, lock or deletion guard held past its release.
The static exec-helper tests stage through a temporary name and retry a
spawn that meets the brief inherited write descriptor.
