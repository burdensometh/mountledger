# Mixed subtree clone:
#   - unlisted mounts inherit the source propagation identity (same peer/slave
#     group ids), so they keep synchronizing with the source;
#   - every listed subtree (root plus all descendants) is copied private,
#     cutting peer and slave relationships.
namespace create source
propagation source / shared
mount source /keep shared-area op-keep
mount source /cut private-area op-cut
mount source /cut/inner nested op-inner
propagation source /keep shared
propagation source /cut slave 1

# Clone source into dst, carving /cut (and /cut/inner) out as private.
namespace clone-mixed source dst /cut

# Source-side activity after the clone:
#   /keep/child fans out to the inherited shared /keep in dst;
#   /root-event reaches dst's inherited shared root and the source's own
#   slave /cut, but never dst's private /cut subtree.
mount source /keep/child child-area op-keep-child
mount source /root-event root-area op-root-event

# Activity inside dst's private subtree stays local.
mount dst /cut/local-only local-area op-dst-local

view source
view dst
validate
