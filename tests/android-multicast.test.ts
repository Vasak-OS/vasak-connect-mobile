/**
 * Guarda del descubrimiento mDNS en Android.
 *
 * Sin el permiso `CHANGE_WIFI_MULTICAST_STATE` y sin un `MulticastLock`
 * sostenido, Android descarta los paquetes multicast: el teléfono no recibe los
 * anuncios `_vasakconnect._tcp` del escritorio y la app no descubre nada, sin
 * error ni registro. Es el modo de falla silencioso que esta guarda impide.
 *
 * `src-tauri/gen/android` está versionado a propósito: si alguien regenera el
 * proyecto con `tauri android init` y pisa el manifest o `MainActivity.kt`, esta
 * prueba se pone en rojo.
 */

import { describe, expect, test } from 'bun:test';

const manifest = await Bun.file(
	new URL('../src-tauri/gen/android/app/src/main/AndroidManifest.xml', import.meta.url),
).text();

const mainActivity = await Bun.file(
	new URL(
		'../src-tauri/gen/android/app/src/main/java/ar/net/vasak/os/ConnectMobile/MainActivity.kt',
		import.meta.url,
	),
).text();

/** Las líneas de código, sin comentarios, para que un comentario no cuente como código. */
function sinComentarios(fuente: string): string {
	return fuente
		.replace(/<!--[\s\S]*?-->/g, '')
		.replace(/\/\*[\s\S]*?\*\//g, '')
		.replace(/^\s*\/\/.*$/gm, '');
}

describe('permisos de multicast en el manifest de Android', () => {
	const xml = sinComentarios(manifest);

	test('declara CHANGE_WIFI_MULTICAST_STATE para poder tomar el MulticastLock', () => {
		expect(xml).toMatch(/<uses-permission[^>]*android\.permission\.CHANGE_WIFI_MULTICAST_STATE/);
	});

	test('declara ACCESS_WIFI_STATE para consultar la red Wi-Fi', () => {
		expect(xml).toMatch(/<uses-permission[^>]*android\.permission\.ACCESS_WIFI_STATE/);
	});
});

describe('MulticastLock en MainActivity', () => {
	const kt = sinComentarios(mainActivity);

	test('crea el MulticastLock y lo toma con acquire()', () => {
		expect(kt).toContain('createMulticastLock');
		expect(kt).toMatch(/\bacquire\(\)/);
	});

	test('suelta el MulticastLock con release() dentro de onDestroy', () => {
		const desde = kt.indexOf('onDestroy');
		expect(desde).toBeGreaterThan(-1);
		expect(kt.slice(desde)).toMatch(/\.release\(\)/);
	});
});
