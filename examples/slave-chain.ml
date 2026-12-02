# A three-level master -> slave -> slave chain. The first slave command on each
# namespace reports that namespace's owning peer group, which becomes the master
# group for the next level down.
namespace create master
propagation master / shared
namespace create middle
namespace create leaf
propagation middle / slave 1
propagation leaf / slave 2
mount master /from-master fs-a op-master
view master
view middle
view leaf
# Events created in a slave namespace continue downward but never flow back up.
mount middle /from-middle fs-b op-middle
view leaf
view master
