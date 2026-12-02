# Partial fan-out with replayable events and source-revocation cancellation.
namespace create source
propagation source / shared
namespace clone source peer shared

# The second recipient fails transiently after the source-side mount is applied.
failpoint on propagation.after_first
mount source /cache tmpfs op-cache
# First call already returned: mounts=<applied> pending=<failed recipients>.
failpoint off propagation.after_first
# Same operation number resumes only the pending peer target.
mount source /cache tmpfs op-cache
events op-cache
view peer

# A second operation stays unfinished; revoking its source mount turns the
# pending recipient into a cancellation record.
failpoint on propagation.after_first
mount source /doomed tmpfs op-doom
unmount source /doomed
cancellations
events op-doom
# Retrying the same operation no longer creates the revoked recipient.
failpoint off propagation.after_first
mount source /doomed tmpfs op-doom
validate
