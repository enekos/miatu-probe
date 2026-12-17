/**
 * `node --require @miatu/probe/register app.js`: the CommonJS door to the
 * same start-up as the ES module entry. Where `require` can load an ES module
 * the probe starts before the application's first line; elsewhere, one turn later.
 */
try {
  require('./register.js');
} catch {
  import('./register.js').catch(() => {
    // A probe that cannot load must leave the application alone.
  });
}
