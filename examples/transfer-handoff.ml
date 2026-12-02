# Reference transfer to another local client with a durable transfer number.
# The handoff preserves the mount generation: the old reference number dies,
# the new reference reads the same detached instance, and retrying the same
# transfer number (lost receipt) replays the same new reference without
# touching the reference count. Completed and pending transfers both survive
# checkpoint/reopen with the same ownership result.
namespace create app
mount app /data volume-A op-data
open app /data
open app /data
unmount app /data local

# First holder hands ref 1 to client-b under transfer number tx-done; the
# receipt is retried once to simulate a lost acknowledgement.
transfer 1 client-b tx-done
transfer 1 client-b tx-done

# Ref 2 is handed to client-c under tx-pending; its receipt is not retried
# before the checkpoint (the confirmation is still pending).
transfer 2 client-c tx-pending

inspect-ref 3
inspect-ref 4
transfers
checkpoint transfer-handoff.state
reopen transfer-handoff.state

# After reopen both transfers own the same outcomes; retries return the same
# new reference numbers and keep the mount reference count at two.
transfer 1 client-b tx-done
transfer 2 client-c tx-pending
inspect-ref 3
inspect-ref 4
validate
close 3
close 4
validate
