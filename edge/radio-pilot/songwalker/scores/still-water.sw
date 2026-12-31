// 432 Hz | Cmaj9 – Am9 – Fmaj9 – G6sus4 | common tone E4
track.beatsPerMinute = 40;
track.tuningPitch = 432;
song.endMode = 'release';
const root = Oscillator({type: 'sine', attack: 2.9, decay: 2, sustain: 0.63, release: 3.6});
const pad = Oscillator({type: 'sine', attack: 3.6, decay: 2.2, sustain: 0.65, release: 5.5});
const bridge = Oscillator({type: 'sine', attack: 4.6, decay: 3, sustain: 0.67, release: 7});

floor(root);
inner(pad);
upper(pad);
air(pad);
common(bridge);

track floor(instrument) {
    track.instrument = instrument;
    // Pass 1
    C3*10@3.25 4
    A2*10@3.25 4
    F2*10@3.25 4
    G2*10@3.25 4
    // Pass 2
    C3*10@3.25 4
    A2*10@3.25 4
    F2*10@3.25 4
    G2*10@3.25 4
}

track inner(instrument) {
    track.instrument = instrument;
    // Pass 1
    G3*7@3.9 4
    G3*7@3.9 4
    A3*7@3.9 4
    C4*7@3.9 4
    // Pass 2
    G3*7@3.9 4
    G3*7@3.9 4
    A3*7@3.9 4
    C4*7@3.9 4
}

track upper(instrument) {
    track.instrument = instrument;
    // Pass 1
    B3*6@4.1 4
    B3*6@4.1 4
    G4*6@4.1 4
    A4*6@4.1 4
    // Pass 2
    B3*6@4.1 4
    B3*6@4.1 4
    G4*6@4.1 4
    A4*6@4.1 4
}

track air(instrument) {
    track.instrument = instrument;
    // Pass 1
    D5*4@4 4
    C5*4@4 4
    C5*4@4 4
    D5*4@4 4
    // Pass 2
    D5*4@4 4
    C5*4@4 4
    C5*4@4 4
    D5*4@4 4
}

track common(instrument) {
    track.instrument = instrument;
    E4*11@32 32
}
