import { expect, test } from "bun:test";
import { RegistryChannel } from "./registry-channel";

test("sync observes changes and disconnect invalidates the snapshot", async () => {
	const channel = new RegistryChannel(process.execPath, ["-e", `
		const emit = value => console.log(JSON.stringify(value));
		emit({type: 'hello', protocol: 1, version: '0.43.0'});
		emit({type: 'snapshot', sessions: [{id: 'old'}]});
		require('node:readline').createInterface({input: process.stdin}).on('line', line => {
			emit({type: 'removed', id: 'old'});
			emit({type: 'changed', session: {id: 'new'}});
			emit({type: 'synced', sync: JSON.parse(line).sync});
		});
	`], process.env);
	try {
		expect(await channel.sync()).toEqual({ sessions: [{ id: "new" }] });
		expect(channel.version).toBe("0.43.0");
	} finally {
		channel.close("disconnected");
	}
	expect(await channel.sync()).toEqual({ sessions: [], error: "disconnected" });
});
