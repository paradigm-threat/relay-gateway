// Under the Hill. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);

track floor(instrument) {
    track.instrument = instrument;
    A1*12@16 14
    F2*12@16 14
    C2*12@16 14
    G2*12@16 14
    A1*12@16 14
    C2*12@16 14
    F2*12@16 14
    G2*12@16 14
}

track body(instrument) {
    track.instrument = instrument;
    E3*5@15 14
    C4*5@15 14
    G3*5@15 14
    D4*5@15 14
    E3*5@15 14
    G3*5@15 14
    C4*5@15 14
    D4*5@15 14
}

track still(instrument) {
    track.instrument = instrument;
    A3*5@112 112
}
