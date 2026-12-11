# NPC portraits

Double-click **Get NPC Portraits.bat**. It reads the exact Crucible NPC identities
from your selected client and prepares `runtime/npc-portraits`. The server works
entirely from this folder: no Elysian checkout, credentials or running internet
connection is needed after preparation. Your players' own portraits remain in
the universe database.

The tool alone downloads 512-pixel JPEGs from the [official image service](https://developers.eveonline.com/docs/services/image-server/).
It checks existing files, skips valid ones, uses eight bounded download workers
and writes a receipt listing missing images and failures. Run it again to resume.
Unavailable NPCs remain missing; another pilot's picture is never substituted.
The server derives smaller sizes lazily on background workers and keeps a bounded
cache. Restart the server after replacing a cached image.

These are current official portraits for identities verified in Crucible, a
modern cosmetic seed rather than recovered 2012 artwork. Images and receipts
remain private runtime data and must not be committed to Git.

For offline verification, run `Get NPC Portraits.bat -VerifyOnly`. To reduce
download concurrency, append `-Workers 4`.
