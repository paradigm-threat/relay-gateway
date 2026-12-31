// 432 Hz | Abmaj9 – Cm7/G – Fm9 – Dbmaj9 | common tone Eb4
track.beatsPerMinute = 36;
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
    Ab2*10@3.25 4
    G2*10@3.25 4
    F2*10@3.25 4
    Db3*10@3.25 4
    // Pass 2
    Ab2*10@3.25 4
    G2*10@3.25 4
    F2*10@3.25 4
    Db3*10@3.25 4
}

track inner(instrument) {
    track.instrument = instrument;
    // Pass 1
    C3*7@3.9 4
    Bb3*7@3.9 4
    Ab3*7@3.9 4
    Ab3*7@3.9 4
    // Pass 2
    C3*7@3.9 4
    Bb3*7@3.9 4
    Ab3*7@3.9 4
    Ab3*7@3.9 4
}

track upper(instrument) {
    track.instrument = instrument;
    // Pass 1
    G4*6@4.1 4
    G4*6@4.1 4
    G4*6@4.1 4
    F4*6@4.1 4
    // Pass 2
    G4*6@4.1 4
    G4*6@4.1 4
    G4*6@4.1 4
    F4*6@4.1 4
}

track air(instrument) {
    track.instrument = instrument;
    // Pass 1
    Bb5*4@4 4
    C5*4@4 4
    C5*4@4 4
    C5*4@4 4
    // Pass 2
    Bb5*4@4 4
    C5*4@4 4
    C5*4@4 4
    C5*4@4 4
}

track common(instrument) {
    track.instrument = instrument;
    Eb4*11@32 32
}
