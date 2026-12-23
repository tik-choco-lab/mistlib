// OPFS has no create-if-absent write. Serialize marker creation across tabs,
// and only create on NotFoundError. Never truncate an existing marker.
export async function openFormat(dir, name, initial, limit) {
  return navigator.locks.request("mistlib-blocks/FORMAT", async () => {
    let handle;
    try {
      handle = await dir.getFileHandle(name);
    } catch (error) {
      if (error.name !== "NotFoundError") throw error;
      handle = await dir.getFileHandle(name, { create: true });
      const writer = await handle.createWritable();
      await writer.write(initial);
      await writer.close();
    }
    const file = await handle.getFile();
    if (file.size > limit) throw new Error("FORMAT is too large");
    return new Uint8Array(await file.arrayBuffer());
  });
}
