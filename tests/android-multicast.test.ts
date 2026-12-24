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

/**
 * Quita los comentarios (HTML, de bloque y de línea, incluidos los que van al
 * final de una línea de código) sin tocar el contenido de las cadenas entre
 * comillas dobles, para que una URL dentro de un string no se corte en `//`.
 */
export function sinComentarios(fuente: string): string {
	const sinHtml = fuente.replace(/<!--[\s\S]*?-->/g, '');
	let salida = '';
	let i = 0;
	while (i < sinHtml.length) {
		const c = sinHtml[i];
		const sig = sinHtml[i + 1];
		if (c === '"') {
			let j = i + 1;
			while (j < sinHtml.length && sinHtml[j] !== '"') {
				if (sinHtml[j] === '\\') j++;
				j++;
			}
			salida += sinHtml.slice(i, j + 1);
			i = j + 1;
		} else if (c === '/' && sig === '*') {
			const fin = sinHtml.indexOf('*/', i + 2);
			i = fin === -1 ? sinHtml.length : fin + 2;
		} else if (c === '/' && sig === '/') {
			while (i < sinHtml.length && sinHtml[i] !== '\n') i++;
		} else {
			salida += c;
			i++;
		}
	}
	return salida;
}

/** El cuerpo (entre llaves balanceadas) del método `fun <nombre>`, o null si no existe. */
export function cuerpoDeMetodo(kt: string, nombre: string): string | null {
	const firma = new RegExp(`\\bfun\\s+${nombre}\\s*\\(`).exec(kt);
	if (!firma) return null;
	const abre = kt.indexOf('{', firma.index);
	if (abre === -1) return null;
	let nivel = 0;
	for (let i = abre; i < kt.length; i++) {
		if (kt[i] === '{') nivel++;
		else if (kt[i] === '}' && --nivel === 0) return kt.slice(abre + 1, i);
	}
	return null;
}

/** Las dos condiciones que la guarda exige sobre el código Kotlin. */
export function tomaElLock(kt: string): boolean {
	const cuerpo = cuerpoDeMetodo(kt, 'onCreate') ?? '';
	return /createMulticastLock/.test(cuerpo) && /\bacquire\(\)/.test(cuerpo);
}

export function sueltaElLock(kt: string): boolean {
	const cuerpo = cuerpoDeMetodo(kt, 'onDestroy') ?? '';
	return /\bmulticastLock\b/.test(cuerpo) && /\.release\(\)/.test(cuerpo);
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

	test('crea el MulticastLock y lo toma con acquire() dentro de onCreate', () => {
		expect(tomaElLock(kt)).toBe(true);
	});

	test('suelta el MulticastLock con release() dentro de onDestroy', () => {
		expect(sueltaElLock(kt)).toBe(true);
	});
});

describe('la guarda no se deja evadir', () => {
	const base = `class A {
  override fun onCreate(b: Bundle?) {
    multicastLock = wifi.createMulticastLock("x").apply {
      setReferenceCounted(false)
      acquire()
    }
  }
  override fun onDestroy() {
    multicastLock?.let { if (it.isHeld) it.release() }
  }
}`;

	test('la variante sana pasa ambas aserciones', () => {
		const kt = sinComentarios(base);
		expect(tomaElLock(kt)).toBe(true);
		expect(sueltaElLock(kt)).toBe(true);
	});

	test('un acquire() sólo en un comentario al final de línea no cuenta', () => {
		const evasion = base.replace('      acquire()', '      setReferenceCounted(false) // acquire()');
		expect(tomaElLock(sinComentarios(evasion))).toBe(false);
	});

	test('un release() en un comentario al final de línea no cuenta', () => {
		const evasion = base.replace(
			'multicastLock?.let { if (it.isHeld) it.release() }',
			'super.onDestroy() // multicastLock?.release()',
		);
		expect(sueltaElLock(sinComentarios(evasion))).toBe(false);
	});

	test('un release() movido a un helper debajo de onDestroy vacío no cuenta', () => {
		const evasion = `class A {
  override fun onDestroy() {
    super.onDestroy()
  }
  private fun soltar() {
    multicastLock?.release()
  }
}`;
		expect(sueltaElLock(sinComentarios(evasion))).toBe(false);
	});

	test('un acquire() en un helper fuera de onCreate no cuenta', () => {
		const evasion = `class A {
  override fun onCreate(b: Bundle?) {
    super.onCreate(b)
  }
  private fun tomar() {
    wifi.createMulticastLock("x").acquire()
  }
}`;
		expect(tomaElLock(sinComentarios(evasion))).toBe(false);
	});

	test('no corta una URL dentro de un string', () => {
		expect(sinComentarios('val u = "http://x.y/z" // nota')).toBe('val u = "http://x.y/z" ');
	});
});
