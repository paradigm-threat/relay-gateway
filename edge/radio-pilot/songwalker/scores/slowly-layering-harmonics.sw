// Original Sleep study, A4 = 432 Hz.
track.beatsPerMinute = 60;
track.tuningPitch = 432;
song.endMode = 'release';
const baseVoice = Oscillator({type: 'sine', attack: 17, decay: 5, sustain: 0.74, release: 17});
base(baseVoice);
const octaveVoice = Oscillator({type: 'sine', attack: 20, decay: 5, sustain: 0.74, release: 15});
octave(octaveVoice);
const thirdVoice = Oscillator({type: 'sine', attack: 19, decay: 5, sustain: 0.74, release: 15});
third(thirdVoice);
const fourthVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.74, release: 13});
fourth(fourthVoice);
const fifthVoice = Oscillator({type: 'sine', attack: 25, decay: 5, sustain: 0.74, release: 17});
fifth(fifthVoice);

track base(voice) {
    track.instrument = voice;
    A2*12@102 102
}

track octave(voice) {
    track.instrument = voice;
    7
    A3*7@42 52
    A3*5@32 43
}

track third(voice) {
    track.instrument = voice;
    24
    E4*5@59 78
}

track fourth(voice) {
    track.instrument = voice;
    40
    A4*4@43 62
}

track fifth(voice) {
    track.instrument = voice;
    56
    Db5*3@46 46
}
