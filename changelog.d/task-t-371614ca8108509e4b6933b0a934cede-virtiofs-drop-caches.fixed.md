Colima VirtioFS cache release now drops the guest page cache as well (`drop_caches=3`), so inodes pinned by resident pages no longer retain host handles.
