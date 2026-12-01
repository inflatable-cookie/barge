Fixed a regression where older clients rejected the new `load` field in
`barged` state responses. Load is now opt-in, and clients ignore unknown
response fields while keeping requests strict.
