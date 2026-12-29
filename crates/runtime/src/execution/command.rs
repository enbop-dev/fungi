use sha2::{Digest, Sha256};
use wasmtime::{
    Config, Engine, Result, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, Linker, ResourceTable},
};
use wasmtime_wasi::{I32Exit, WasiCtx, WasiCtxView, WasiView, p2::bindings::CommandPre};

const FUEL: u64 = 200_000_000;
const MEMORY: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 4;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

struct CachedComponent {
    key: (usize, [u8; 32]),
    component: Component,
    image_bytes: usize,
}

/// Shared by the commands of a single parent, independent of its CLI flags.
pub(crate) struct CommandEngine {
    linker: Linker<Context>,
    // Entries belong to this engine only, least recently used first.
    cache: Vec<CachedComponent>,
}

impl CommandEngine {
    pub(crate) fn new() -> Result<Self> {
        let engine = Engine::new(Config::new().consume_fuel(true))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
        Ok(Self {
            linker,
            cache: Vec::new(),
        })
    }

    pub(crate) fn prepare(&mut self, bytes: &[u8]) -> Result<Command> {
        let key = (bytes.len(), Sha256::digest(bytes).into());
        if let Some(index) = self.cache.iter().position(|entry| entry.key == key) {
            let hit = self.cache.remove(index);
            let command = self.link(&hit.component)?;
            self.cache.push(hit);
            return Ok(command);
        }

        let component = Component::from_binary(self.linker.engine(), bytes)?;
        let command = self.link(&component)?;
        let image = component.image_range();
        self.remember(CachedComponent {
            key,
            component,
            image_bytes: image.end.addr() - image.start.addr(),
        });
        Ok(command)
    }

    fn link(&self, component: &Component) -> Result<Command> {
        let pre = self.linker.instantiate_pre(component)?;
        Ok(Command(CommandPre::new(pre)?))
    }

    fn remember(&mut self, entry: CachedComponent) {
        // Active commands can keep evicted images alive independently of the cache.
        if entry.image_bytes > MAX_IMAGE_BYTES {
            return;
        }
        let mut used = self.cache.iter().map(|e| e.image_bytes).sum::<usize>();
        while self.cache.len() >= MAX_ENTRIES || used > MAX_IMAGE_BYTES - entry.image_bytes {
            used -= self.cache.remove(0).image_bytes;
        }
        self.cache.push(entry);
    }
}

pub(crate) struct Command(CommandPre<Context>);

impl Command {
    #[cfg(test)]
    pub(crate) fn image_start(&self) -> usize {
        self.0.instance_pre().component().image_range().start.addr()
    }

    pub(crate) async fn run(self, wasi: WasiCtx) -> Result<u32> {
        let mut store = Store::new(self.0.engine(), Context::new(wasi));
        store.limiter(|cx| &mut cx.limits);
        store.set_fuel(FUEL)?;
        store.fuel_async_yield_interval(Some(100_000))?;
        let cmd = self.0.instantiate_async(&mut store).await?;
        match cmd.wasi_cli_run().call_run(&mut store).await {
            Ok(Ok(())) => Ok(0),
            Ok(Err(())) => Ok(1),
            Err(error) => Ok(error.downcast::<I32Exit>()?.0.try_into()?),
        }
    }
}

struct Context {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl Context {
    fn new(wasi: WasiCtx) -> Self {
        Self {
            wasi,
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new().memory_size(MEMORY).build(),
        }
    }
}

impl WasiView for Context {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_valid_commands_enter_the_cache() -> Result<()> {
        let mut engine = CommandEngine::new()?;
        assert!(engine.prepare(b"invalid").is_err());
        assert!(engine.prepare(&wat::parse_str("(component)")?).is_err());
        assert!(engine.cache.is_empty());
        Ok(())
    }

    #[test]
    fn mapped_image_budget_evicts_lru_and_skips_oversized_images() -> Result<()> {
        let mut engine = CommandEngine::new()?;
        let component =
            Component::from_binary(engine.linker.engine(), &wat::parse_str("(component)")?)?;
        // Supply image sizes directly to exercise the boundary without large allocations.
        let entry = |id, image_bytes| CachedComponent {
            key: (id, [0; 32]),
            component: component.clone(),
            image_bytes,
        };
        engine.remember(entry(1, 1));
        engine.remember(entry(2, MAX_IMAGE_BYTES - 1));
        engine.remember(entry(3, MAX_IMAGE_BYTES + 1));
        assert_eq!(engine.cache.len(), 2);
        engine.remember(entry(4, 1));
        assert_eq!(engine.cache.len(), 2);
        assert_eq!(engine.cache[0].key.0, 2);
        assert_eq!(engine.cache[1].key.0, 4);
        engine.remember(entry(5, MAX_IMAGE_BYTES));
        assert_eq!(engine.cache.len(), 1);
        assert_eq!(engine.cache[0].key.0, 5);
        Ok(())
    }
}
