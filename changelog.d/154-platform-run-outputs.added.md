Remote runs can declare output files. `barged` collects them with a size cap and a SHA-256 digest, and `barge run output` fetches one to a path only once its bytes match.
