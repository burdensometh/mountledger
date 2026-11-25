namespace create app
mount app /data volume-A op-data
open app /data
unmount app /data local
inspect-ref 1
checkpoint mountledger.state
reopen mountledger.state
inspect-ref 1
close 1
validate

