namespace create source
mount source /srv volume op-srv
propagation source /srv shared
mount source /srv/conf settings op-conf ro
mount source /srv/data work op-data
mount source /elsewhere other op-other
# Copy only /srv as the root of a new namespace; the shared group is snapshotted.
namespace clone source /srv app shared
view source
view app
# The source keeps its original group; the clone has its own, so this event
# stays inside the source namespace.
mount source /srv/cache tmpfs op-cache
view source
view app
validate
