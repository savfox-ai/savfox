# App Server Test Client
Exercises simple `savfox app-server` flows end-to-end, logging JSON-RPC messages sent between client and server to stdout.

The client allows 60 seconds per request and five minutes for the next
notification. It stops on frames larger than 8 MiB or more than 1,024
notifications pending during a request. Failure diagnostics include the
request ID and most recent notification method.
