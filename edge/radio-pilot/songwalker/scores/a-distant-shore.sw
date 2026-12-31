// A Distant Shore. Original SongWalker sleep study.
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
    G2*12@16 14
    Eb2*12@16 14
    Bb1*12@16 14
    F2*12@16 14
    G2*12@16 14
    Bb1*12@16 14
    Eb2*12@16 14
    F2*12@16 14
}

track body(instrument) {
    track.instrument = instrument;
    D4*5@15 14
    Bb3*5@15 14
    F3*5@15 14
    C4*5@15 14
    D4*5@15 14
    F3*5@15 14
    Bb3*5@15 14
    C4*5@15 14
}

track still(instrument) {
    track.instrument = instrument;
    G3*5@112 112
}
