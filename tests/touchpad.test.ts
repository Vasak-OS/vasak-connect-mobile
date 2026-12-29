import { beforeEach, describe, expect, test } from 'bun:test';
import {
	FLUSH_MS,
	POINTER_GAIN,
	type PointerInput,
	SCROLL_PX_PER_STEP,
	TAP_MAX_MS,
	TAP_SLOP_PX,
	TouchpadGestures,
} from '../src/tools/touchpad';

/** Un reloj y un agendador manuales: nada de esperar de verdad. */
function armar() {
	const eventos: PointerInput[] = [];
	let reloj = 1000;
	let pendiente: (() => void) | null = null;
	let agendados = 0;
	let cancelados = 0;
	const gestos = new TouchpadGestures({
		emit: (e) => eventos.push(e),
		now: () => reloj,
		schedule: (fn) => {
			agendados++;
			pendiente = fn;
			return () => {
				cancelados++;
				pendiente = null;
			};
		},
	});
	return {
		gestos,
		eventos,
		avanzar: (ms: number) => {
			reloj += ms;
		},
		/** Dispara el vaciado diferido, como si venciera el plazo. */
		vencer: () => pendiente?.(),
		hayPendiente: () => pendiente !== null,
		agendados: () => agendados,
		cancelados: () => cancelados,
	};
}

let t: ReturnType<typeof armar>;
beforeEach(() => {
	t = armar();
});

describe('touchpad: un dedo', () => {
	test('un toque corto y quieto es un clic izquierdo (presionar y soltar)', () => {
		t.gestos.down(1, 100, 100);
		t.avanzar(100);
		t.gestos.up(1);
		expect(t.eventos).toEqual([
			{ event: 'pointer_button', button: 'left', pressed: true },
			{ event: 'pointer_button', button: 'left', pressed: false },
		]);
	});

	test('un toque más largo que el máximo no es clic', () => {
		t.gestos.down(1, 100, 100);
		t.avanzar(TAP_MAX_MS + 1);
		t.gestos.up(1);
		expect(t.eventos).toEqual([]);
	});

	test('un toque justo en el máximo todavía es clic', () => {
		t.gestos.down(1, 100, 100);
		t.avanzar(TAP_MAX_MS);
		t.gestos.up(1);
		expect(t.eventos).toHaveLength(2);
	});

	test('un toque que se mueve más que la tolerancia no es clic', () => {
		t.gestos.down(1, 100, 100);
		t.gestos.move(1, 100 + TAP_SLOP_PX + 1, 100);
		t.avanzar(50);
		t.gestos.up(1);
		expect(t.eventos.some((e) => e.event === 'pointer_button')).toBe(false);
	});

	test('un temblor dentro de la tolerancia sigue siendo clic', () => {
		t.gestos.down(1, 100, 100);
		t.gestos.move(1, 103, 100);
		t.avanzar(50);
		t.gestos.up(1);
		expect(t.eventos.filter((e) => e.event === 'pointer_button')).toHaveLength(2);
	});

	test('mover el dedo manda un pointer_motion relativo con la ganancia', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 10, -5);
		t.vencer();
		expect(t.eventos).toEqual([
			{
				event: 'pointer_motion',
				dx: Math.trunc(10 * POINTER_GAIN),
				dy: Math.trunc(-5 * POINTER_GAIN),
			},
		]);
	});

	test('la fracción que no se pudo emitir se arrastra al próximo envío', () => {
		// Se cruza el umbral del tap: 11 px * 1.6 = 17.6 → emite 17 y deja 0.375 px de dedo.
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, TAP_SLOP_PX + 1, 0);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_motion', dx: 17, dy: 0 }]);
		// Otro píxel: 0.375 + 1 = 1.375 px * 1.6 = 2.2 → emite 2 (sin arrastre serían 1).
		t.gestos.move(1, TAP_SLOP_PX + 2, 0);
		t.gestos.flush();
		expect(t.eventos[1]).toEqual({ event: 'pointer_motion', dx: 2, dy: 0 });
	});

	test('una fracción menor que un píxel no emite nada hasta juntar uno', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, TAP_SLOP_PX + 1, 0);
		t.gestos.flush(); // 17.6 → emite 17, quedan 0.375 px
		expect(t.eventos).toHaveLength(1);
		t.gestos.move(1, TAP_SLOP_PX + 1.2, 0); // 0.575 px * 1.6 = 0.92
		t.gestos.flush();
		expect(t.eventos).toHaveLength(1);
		t.gestos.move(1, TAP_SLOP_PX + 1.4, 0); // 0.775 px * 1.6 = 1.24
		t.gestos.flush();
		expect(t.eventos).toHaveLength(2);
		expect(t.eventos[1]).toEqual({ event: 'pointer_motion', dx: 1, dy: 0 });
	});

	test('un temblor de tap no mueve el cursor, sólo hace el clic', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 3, 2);
		t.gestos.move(1, 6, 4);
		t.gestos.flush();
		t.avanzar(50);
		t.gestos.up(1);
		expect(t.eventos.some((e) => e.event === 'pointer_motion')).toBe(false);
		expect(t.eventos.filter((e) => e.event === 'pointer_button')).toHaveLength(2);
		expect(t.agendados()).toBe(0);
	});

	test('al cruzar el umbral se emite de una todo lo acumulado', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 4, 0);
		t.gestos.move(1, 8, 0);
		expect(t.eventos).toEqual([]);
		expect(t.agendados()).toBe(0);
		t.gestos.move(1, 12, 0); // total 12 px > TAP_SLOP_PX
		expect(t.agendados()).toBe(1);
		t.vencer();
		expect(t.eventos).toEqual([
			{ event: 'pointer_motion', dx: Math.trunc(12 * POINTER_GAIN), dy: 0 },
		]);
	});
});

describe('touchpad: agrupado por tiempo', () => {
	test('varios movimientos seguidos se agrupan en un solo envío', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 5, 0);
		t.gestos.move(1, 10, 0);
		t.gestos.move(1, 15, 0);
		expect(t.eventos).toEqual([]);
		expect(t.agendados()).toBe(1);
		t.vencer();
		expect(t.eventos).toEqual([
			{ event: 'pointer_motion', dx: Math.trunc(15 * POINTER_GAIN), dy: 0 },
		]);
	});

	test('se agenda con el plazo de FLUSH_MS y se vuelve a agendar tras vaciar', () => {
		const plazos: number[] = [];
		let fn: (() => void) | null = null;
		const g = new TouchpadGestures({
			emit: () => {},
			now: () => 0,
			schedule: (f, ms) => {
				plazos.push(ms);
				fn = f;
				return () => {};
			},
		});
		g.down(1, 0, 0);
		g.move(1, TAP_SLOP_PX + 1, 0);
		(fn as unknown as () => void)();
		g.move(1, TAP_SLOP_PX + 6, 0);
		expect(plazos).toEqual([FLUSH_MS, FLUSH_MS]);
	});

	test('levantar el dedo vacía lo pendiente y cancela el agendado', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 20, 0);
		t.gestos.up(1);
		expect(t.eventos).toEqual([
			{ event: 'pointer_motion', dx: Math.trunc(20 * POINTER_GAIN), dy: 0 },
		]);
		expect(t.hayPendiente()).toBe(false);
	});
});

describe('touchpad: dos dedos', () => {
	test('mover dos dedos hacia abajo manda scroll natural (signo invertido) en pasos', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.move(1, 0, SCROLL_PX_PER_STEP * 2);
		t.gestos.move(2, 50, SCROLL_PX_PER_STEP * 2);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: 0, dy: -2 }]);
	});

	test('el desplazamiento es el promedio de los dedos, no la suma', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		// Sólo un dedo se mueve 48 px: aporta 24 = un paso.
		t.gestos.move(1, 0, 48);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: 0, dy: -1 }]);
	});

	test('menos de un paso no emite y el resto se arrastra', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.move(1, 0, SCROLL_PX_PER_STEP * 0.6);
		t.gestos.move(2, 50, SCROLL_PX_PER_STEP * 0.6);
		t.gestos.flush();
		expect(t.eventos).toEqual([]);
		t.gestos.move(1, 0, SCROLL_PX_PER_STEP * 0.6 + SCROLL_PX_PER_STEP);
		t.gestos.move(2, 50, SCROLL_PX_PER_STEP * 0.6 + SCROLL_PX_PER_STEP);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: 0, dy: -1 }]);
	});

	test('el scroll horizontal usa dx', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 0, 50);
		t.gestos.move(1, SCROLL_PX_PER_STEP, 0);
		t.gestos.move(2, SCROLL_PX_PER_STEP, 50);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: -1, dy: 0 }]);
	});

	test('con dos dedos no se manda movimiento de puntero', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.move(1, 0, 100);
		t.gestos.move(2, 50, 100);
		t.gestos.flush();
		expect(t.eventos.some((e) => e.event === 'pointer_motion')).toBe(false);
	});

	test('un toque corto con dos dedos es clic derecho, no izquierdo', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.avanzar(80);
		t.gestos.up(1);
		t.gestos.up(2);
		expect(t.eventos).toEqual([
			{ event: 'pointer_button', button: 'right', pressed: true },
			{ event: 'pointer_button', button: 'right', pressed: false },
		]);
	});

	test('dos dedos con un temblor chico por dedo siguen siendo clic derecho', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		// 6 px cada uno: la suma (12) pasaría el umbral, el máximo por dedo (6) no.
		t.gestos.move(1, 6, 0);
		t.gestos.move(2, 50, 6);
		t.avanzar(80);
		t.gestos.up(1);
		t.gestos.up(2);
		expect(t.eventos).toEqual([
			{ event: 'pointer_button', button: 'right', pressed: true },
			{ event: 'pointer_button', button: 'right', pressed: false },
		]);
	});

	test('dos dedos que se desplazan no terminan en clic derecho', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.move(1, 0, 60);
		t.gestos.move(2, 50, 60);
		t.avanzar(80);
		t.gestos.up(1);
		t.gestos.up(2);
		expect(t.eventos.some((e) => e.event === 'pointer_button')).toBe(false);
	});
});

describe('touchpad: cambio de cantidad de dedos', () => {
	test('al levantar un dedo con otro apoyado se descarta el pendiente', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		// Un movimiento a medio paso queda pendiente, sin vaciar.
		t.gestos.move(1, 0, 20);
		t.gestos.move(2, 50, 20);
		t.gestos.up(1);
		expect(t.eventos).toEqual([]);
		expect(t.hayPendiente()).toBe(false);
		// El dedo que queda arranca limpio: sin salto por lo descartado.
		t.gestos.move(2, 50, 21);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_motion', dx: 0, dy: 1 }]);
	});

	test('el dedo que queda continúa como movimiento de puntero', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.up(1);
		t.gestos.move(2, 60, 50);
		t.gestos.flush();
		expect(t.eventos).toEqual([
			{
				event: 'pointer_motion',
				dx: Math.trunc(10 * POINTER_GAIN),
				dy: Math.trunc(50 * POINTER_GAIN),
			},
		]);
	});

	test('al levantar un tercer dedo quedando dos se mantiene el scroll', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.down(3, 100, 0);
		t.gestos.up(3);
		// Quedan dos dedos: sigue siendo scroll, no movimiento de puntero.
		t.gestos.move(1, 0, SCROLL_PX_PER_STEP * 2);
		t.gestos.move(2, 50, SCROLL_PX_PER_STEP * 2);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: 0, dy: -2 }]);
	});

	test('al apoyar el segundo dedo no se arrastra el movimiento del primero', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 0.3, 0); // fracción sin emitir
		t.gestos.down(2, 50, 0);
		t.gestos.move(1, 0.3, SCROLL_PX_PER_STEP * 2);
		t.gestos.move(2, 50, SCROLL_PX_PER_STEP * 2);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_scroll', dx: 0, dy: -2 }]);
	});
});

describe('touchpad: cancelar y casos límite', () => {
	test('cancelar descarta lo pendiente y no hace clic', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 30, 0);
		t.gestos.cancel();
		expect(t.hayPendiente()).toBe(false);
		t.gestos.up(1);
		expect(t.eventos).toEqual([]);
	});

	test('cancelar un dedo con otro apoyado no corta el movimiento del que queda', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.gestos.cancelPointer(1);
		t.gestos.move(2, 60, 50);
		t.gestos.flush();
		expect(t.eventos).toEqual([
			{
				event: 'pointer_motion',
				dx: Math.trunc(10 * POINTER_GAIN),
				dy: Math.trunc(50 * POINTER_GAIN),
			},
		]);
	});

	test('cancelar un dedo envenena el tap: levantar después el que queda no hace clic', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.avanzar(50);
		t.gestos.cancelPointer(1);
		t.gestos.up(2);
		expect(t.eventos.filter((e) => e.event === 'pointer_button')).toEqual([]);
	});

	test('un dedo nuevo después de cancelar otro no revive el tap de dos dedos', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.avanzar(50);
		t.gestos.cancelPointer(1);
		t.gestos.down(3, 100, 0);
		t.gestos.up(2);
		t.gestos.up(3);
		expect(t.eventos.filter((e) => e.event === 'pointer_button')).toEqual([]);
	});

	test('sin cancelar, dos dedos quietos levantados en secuencia siguen dando clic derecho', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.down(2, 50, 0);
		t.avanzar(50);
		t.gestos.up(1);
		t.gestos.up(2);
		expect(t.eventos).toEqual([
			{ event: 'pointer_button', button: 'right', pressed: true },
			{ event: 'pointer_button', button: 'right', pressed: false },
		]);
	});

	test('cancelar el último contacto descarta lo pendiente y no hace clic', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 30, 0);
		t.gestos.cancelPointer(1);
		expect(t.hayPendiente()).toBe(false);
		t.gestos.up(1);
		t.gestos.flush();
		expect(t.eventos).toEqual([]);
	});

	test('cancelar un puntero desconocido no hace nada', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.cancelPointer(9);
		t.gestos.move(1, 30, 0);
		t.gestos.flush();
		expect(t.eventos).toEqual([{ event: 'pointer_motion', dx: Math.trunc(30 * POINTER_GAIN), dy: 0 }]);
	});

	test('mover o soltar un puntero desconocido no hace nada', () => {
		t.gestos.move(9, 10, 10);
		t.gestos.up(9);
		t.gestos.flush();
		expect(t.eventos).toEqual([]);
	});

	test('un gesto nuevo después de otro empieza de cero', () => {
		t.gestos.down(1, 0, 0);
		t.gestos.move(1, 50, 0);
		t.gestos.up(1);
		t.eventos.length = 0;
		t.avanzar(1000);
		t.gestos.down(1, 0, 0);
		t.avanzar(50);
		t.gestos.up(1);
		expect(t.eventos).toEqual([
			{ event: 'pointer_button', button: 'left', pressed: true },
			{ event: 'pointer_button', button: 'left', pressed: false },
		]);
	});
});
