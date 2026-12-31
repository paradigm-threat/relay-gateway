// A4 = 432 Hz. Dmaj9 – Bm7 – Gmaj9 – A6sus4.
// F# stays under the transitions. A low triangle adds quiet body to the sine pads.
track.beatsPerMinute = 40;
track.tuningPitch = 432;
song.endMode = 'release';

const low = Oscillator({type: 'sine', attack: 4.2, decay: 2, sustain: 0.73, release: 5.8});
const body = Oscillator({type: 'triangle', attack: 5.5, decay: 2.6, sustain: 0.61, release: 5.2});
const soft = Oscillator({type: 'sine', attack: 5.2, decay: 3.3, sustain: 0.66, release: 7.0});
const bridge = Oscillator({type: 'sine', attack: 4.8, decay: 4.0, sustain: 0.73, release: 10.0});

floor(low);
wood(body);
inner(soft);
upper(soft);
common(bridge);

track floor(instrument) {
    track.instrument = instrument;
    D3*8@7.75 8
    B2*8@7.75 8
    G2*7@7.75 8
    A2*7@7.75 8
    D3*8@7.75 8
    B2*8@7.75 8
    G2*7@7.75 8
    A2*7@7.75 8
}

track wood(instrument) {
    track.instrument = instrument;
    A3*4@7.75 8
    A3*4@7.75 8
    B3*4@7.75 8
    D4*4@7.75 8
    A3*4@7.75 8
    A3*4@7.75 8
    B3*4@7.75 8
    D4*4@7.75 8
}

track inner(instrument) {
    track.instrument = instrument;
    Db4*5@8 8
    D4*5@8 8
    D4*5@8 8
    E4*5@8 8
    Db4*5@8 8
    D4*5@8 8
    D4*5@8 8
    E4*5@8 8
}

track upper(instrument) {
    track.instrument = instrument;
    E5*3@7.5 8
    E5*2@7.5 8
    A4*3@7.5 8
    B4*2@7.5 8
    A4*3@7.5 8
    E5*2@7.5 8
    A4*3@7.5 8
    B4*2@7.5 8
}

track common(instrument) {
    track.instrument = instrument;
    Gb4*9@64 64
}
