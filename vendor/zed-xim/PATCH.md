Source: [zed-industries/xim-rs at 16f35a2](https://github.com/zed-industries/xim-rs/tree/16f35a2c881b815a2b6cdfd6687988e84f8447d8).

The client and GPUI must use the same x11rb connection types. This standalone
copy uses x11rb 0.14 and keeps xim-parser and xim-ctext at the original revision.
It also propagates reset handler errors and spells out builder lifetimes.
Remove the patch once the upstream crate supports x11rb 0.14.
