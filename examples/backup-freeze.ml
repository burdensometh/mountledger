# Backup-style temporary read-only restriction.
namespace create app
propagation app / shared
namespace clone app peer shared
mount app /data volume op-data
mount app /data/keepro special op-keepro ro
open app /data
# Freeze the subtree: every mount under /data becomes effectively read-only,
# while the intrinsic read-only bit of /data/keepro is what survives thaw.
freeze app /data
view app
inspect-ref 1
# A mount propagated elsewhere still appears writable on the unrestricted side.
mount app /outside tmpfs op-outside
view peer
checkpoint backup.state
reopen backup.state
inspect-ref 1
thaw app /data
view app
validate
