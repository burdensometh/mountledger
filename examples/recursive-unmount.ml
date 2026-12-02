# Recursive lazy unmount: the whole subtree detaches in one step, existing
# references keep reading their original instances, and parents are reclaimed
# only after every descendant and their own references are released.
namespace create app
mount app /data volume-data op-data
mount app /data/logs volume-logs op-logs
mount app /data/logs/archive volume-archive op-archive
open app /data
open app /data/logs/archive
view app
unmount app /data
view app
inspect-ref 1
inspect-ref 2
close 2
inspect-ref 1
close 1
validate
