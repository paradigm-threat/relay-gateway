// After the Blue. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'triangle', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);

track floor(instrument) {
    track.instrument = instrument;
    E2*12@16 14
    C2*12@16 14
    G2*12@16 14
    D2*12@16 14
    E2*12@16 14
    G2*12@16 14
    C2*12@16 14
    D2*12@16 14
}

track body(instrument) {
    track.instrument = instrument;
    B3*7@15 14
    G3*7@15 14
    D4*7@15 14
    A3*7@15 14
    B3*7@15 14
    D4*7@15 14
    G3*7@15 14
    A3*7@15 14
}

track still(instrument) {
    track.instrument = instrument;
    E4*5@112 112
}
