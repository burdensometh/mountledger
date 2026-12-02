# Drain a namespace: old open references keep reading the original mounts,
# but no new reference or propagated mount can join from the drain point on.
namespace create source
propagation source / shared
namespace clone source peer shared
mount source /data volume-A op-data
open peer /data
namespace drain peer
# New propagation still reaches active namespaces but never the draining peer.
mount source /extra volume-B op-extra
view source
view peer
inspect-ref 1
# Releasing the last old reference retires the identity and frees the name.
close 1
namespace create peer
view peer
validate
