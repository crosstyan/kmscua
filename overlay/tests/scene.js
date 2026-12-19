import Cairo from 'cairo';
import {Scene, monitorFor, parse} from '../kmscua@kmscua.local/scene.js';

function assert(ok) {
    if (!ok)
        throw new Error('Assertion failed');
}

function rejects(callback) {
    try {
        callback();
    } catch {
        return;
    }
    throw new Error('Accepted an invalid update');
}

const monitor = {x: -1280, y: 0, width: 1280, height: 720};
const video = {type: 'monitor', connector: 'HDMI-A-1', width: 1920, height: 1080};
const lookup = name => name === 'HDMI-1' ? monitor : null;
assert(monitorFor(video, lookup, null) === monitor);
assert(monitorFor({...video, connector: 'primary'}, lookup, monitor) === monitor);
rejects(() => monitorFor({...video, height: 720}, lookup, null));
rejects(() => monitorFor({...video, connector: 'wrong'}, lookup, monitor));
rejects(() => parse('null'));
rejects(() => parse(' '.repeat(16384) + '{}'));

const scene = new Scene(video);
scene.update(parse('{"type":"status","text":"<b>Hi</b>","paused":true}'));
assert(scene.status === '<b>Hi</b>' && scene.paused);
scene.update({type: 'label', text: 'One', id: 'first'});
scene.update({type: 'label', text: 'Two\n三', id: 'second'});
assert(scene.shapes.size === 1 && scene.shapes.get('second').text === 'Two 三');
const rect = {type: 'rect', id: 'rect', x: 0, y: 0, width: 200, height: 50};
scene.update(rect);
scene.update({...rect, x: 10});
assert(scene.shapes.size === 2 && scene.shapes.get('rect').x === 10);
scene.update({type: 'arrow', x: 10, y: 20, end_x: 1920, end_y: 1080});
scene.update({type: 'ink', points: [[0.5, 20], [200, 50]]});
scene.update({type: 'label', x: 1910, y: 1070, text: '<unclosed>'});
const cr = new Cairo.Context(new Cairo.ImageSurface(Cairo.Format.ARGB32, 1280, 720));
scene.paint(cr, 1280, 720);
cr.$dispose();

for (const m of [
    video, {type: 'file', path: '/tmp/x'}, {type: 'status', text: 'abc'},
    {type: 'label', x: 1, text: 'missing y'}, {type: 'label', text: '\uD800'},
    {...rect, id: ''}, {...rect, width: -1}, {...rect, x: 1920},
    {type: 'arrow', x: 0, y: 0, end_x: 0, end_y: Infinity},
    {type: 'ink', points: [[0, -1], [10, 16]]},
    {type: 'ink', points: Array(513).fill([1, 1])},
])
    rejects(() => scene.update(m));
scene.update({type: 'clear', id: 'second'});
assert(!scene.shapes.has('second') && scene.shapes.size === 4);
scene.update({type: 'clear'});
assert(scene.shapes.size === 0);
for (let i = 0; i < 100; i++)
    scene.update({...rect, id: String(i)});
assert(scene.shapes.size === 64 && !scene.shapes.has('0'));
rejects(() => new Scene({...video, controls_only: true}).update(rect));
print('Overlay scene passed');
