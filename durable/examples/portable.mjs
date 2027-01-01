// The command line of `portable` for the WebAssembly version: portable.mjs <file> <command> <argument>
import { readFile } from "node:fs/promises";

const [file, command, argument] = process.argv.slice(2);
const { instance } = await WebAssembly.instantiate(await readFile(file));
const { memory, alloc, save, finish } = instance.exports;

function bytes(result) {
    const unsigned = BigInt.asUintN(64, result);
    return Buffer.from(memory.buffer, Number(unsigned >> 32n), Number(unsigned & 0xffffffffn));
}

if (command === "save") {
    console.log(bytes(save(Number(argument))).toString("hex"));
} else {
    const snapshot = Buffer.from(argument, "hex");
    const address = alloc(snapshot.length);
    new Uint8Array(memory.buffer).set(snapshot, address);
    console.log(bytes(finish(address, snapshot.length)).toString());
}
