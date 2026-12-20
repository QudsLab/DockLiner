// Minimal inline implementation of CodeMirror.defineSimpleMode for the dockerfile mode addon.
// This is a stopgap that provides the API dockerfile.min.js expects. For full simple-mode features,
// replace this file with the official CodeMirror addon/mode/simple.js.
(function(CodeMirror){
  "use strict";
  function ensurePrefix(states){
    var result = {};
    for(var state in states){
      // Non-state keys such as `meta: {lineComment: "#"}` are not rule lists.
      if(states.hasOwnProperty(state) && Array.isArray(states[state])){
        result[state] = states[state].map(function(rule){ return Object.assign({}, rule); });
      }
    }
    return result;
  }
  CodeMirror.defineSimpleMode = function(name, states){
    var prefixedStates = ensurePrefix(states);
    CodeMirror.defineMode(name, function(config){
      return {
        startState: function(){ return { state: "start", regexIndex: 0, stack: [] }; },
        copyState: function(s){ return { state: s.state, regexIndex: s.regexIndex, stack: s.stack.slice() }; },
        token: function(stream, state){
          var rules = prefixedStates[state.state] || prefixedStates.start || [];
          for(var i = 0; i < rules.length; i++){
            var rule = rules[i];
            // `sol: true` is a condition ("only at the start of a line"), not a match.
            if(rule.sol && !stream.sol()) continue;
            if(!rule.regex) continue;
            var start = stream.pos;
            if(!stream.match(rule.regex)) continue;
            // A zero-width match only matters if it changes state.
            if(stream.pos === start && !rule.next && !rule.push && !rule.pop) continue;
            if(rule.pop){
              state.state = state.stack.pop() || "start";
            } else if(rule.push){
              state.stack.push(state.state);
              state.state = rule.push === true ? rule.next : rule.push;
            } else if(rule.next){
              state.state = rule.next;
            }
            // CodeMirror requires every call to consume input.
            if(stream.pos === start) stream.next();
            var tok = rule.token;
            if(Array.isArray(tok)){
              tok = tok.filter(function(t){ return t; })[0] || null;
            }
            return tok === undefined ? null : tok;
          }
          stream.next();
          return null;
        }
      };
    });
  };
})(window.CodeMirror || window.cm);
