# Theme deployment over Matter

Thermostats with theme support expose the vendor-specific theme deployment
cluster `0xFFF1FC01` on endpoint 50. Theme selection on the standard Mode Select
cluster is independent of it. The deployment cluster has these attributes:

| ID  | Name     | Type                        | Access |
| --- | -------- | --------------------------- | ------ |
| 0   | Protocol | uint8 (1)                   | Read   |
| 1   | Request  | Octet string, max 768 bytes | Write  |
| 2   | Response | Octet string, max 768 bytes | Read   |

Requests and replies use the fragmented theme RPC protocol. Each write is
followed by a fresh read of Response; do not use a subscription cache for the
reply. Deployment exchanges require CASE authentication and are isolated by
fabric and controller node.

Endpoint 50 also serves CHIP's Unit Testing cluster `0xFFF1FC05`, with only
its octet string attribute `0x0019` (writable, reads back empty), for
controllers that write only clusters they have a model for. A request written
there goes to the same mailbox as one written to Request; read the reply from
Response.

## Python Matter Server

The unmodified Python Matter Server 8.1.2 accepts raw attribute reads but its
`write_attribute` method looks up a CHIP SDK attribute descriptor by cluster
and attribute ID. The unfr0zen deployment cluster is not part of its standard
descriptor registry.

To enable deployment, run **Python Matter Server 8.1.2** using the included
startup wrapper in place of its `matter-server` entry point. It imports the
vendor descriptors into the server process's CHIP registry before starting the
ordinary server. No standard cluster is repurposed and no server access controls
are disabled.

With the server installed in its own Python environment, copy this directory
into that environment or mount it read-only and use:

```sh
/path/to/server-venv/bin/python /path/to/matter/start.py [existing server arguments]
```

Keep the existing server storage directory, networking settings and command-line
arguments. Do not run a second server against the same storage. The wrapper
rejects other server versions rather than assuming their write API remains
compatible. A stock Home Assistant Matter Server add-on does **not** run this
wrapper; it requires a separately managed server or custom add-on that uses
this entry point. Installing the Home Assistant integration alone does not
register descriptors in the Matter Server process.

The Matter.js server is not supported by this Python extension.

## Tests

In a Python Matter Server environment, run:

```sh
python -m unittest discover -s integrations/matter -v
```

The tests use the installed CHIP SDK registry and Matter Server JSON conversion
to exercise octet-string write and read TLV round trips.
