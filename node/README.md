# @miatu/probe

Continuous profiling for Node.js, sent to miatu as pprof: CPU, event-loop
delay, GC time and live heap, with request labels and source maps applied in
the process.

```sh
MIATU_URL=https://miatu.example MIATU_KEY=mik_… node --import @miatu/probe/register app.js
```

```js
import { withOperation } from '@miatu/probe';
server.on('request', (req, res) => withOperation(`${req.method} /jobs/:id`, () => handle(req, res)));
```

Node 20 or later, no native code, no dependencies. Configuration and the
wire contract: <https://github.com/enekos/miatu-probe>.
