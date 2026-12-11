Machine, display and container lease holds and the account, area and
maintenance locks now unlock explicitly on release instead of merely closing
their descriptor, and lock files open close-on-exec, so a descriptor a
parallel thread's fork inherited cannot keep a released lease or lock held.
The static exec-helper tests stage through a temporary name like production
and retry a spawn that meets the brief inherited write descriptor.
