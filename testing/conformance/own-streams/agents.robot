*** Settings ***
Resource    openai.resource

*** Variables ***
${AGENTS}    ${CURDIR}/../../voice-capture/transcripts/agents-sdk

*** Test Cases ***
Agents SDK handles the recorded tool and interruption scenarios
    File Should Exist    ${AGENTS}/transcript.jsonl
    ${pathlib}=    Import Module    pathlib
    ${root}=    Call Method    ${pathlib}    Path    ${AGENTS}
    ${files}=    Call Method    ${root}    rglob    transcript.jsonl
    @{observed}=    Create List
    FOR    ${path}    IN    @{files}
        Replay Recorded Session    ${path}    ${observed}
    END
    List Should Contain Value    ${observed}    tool_output
    List Should Contain Value    ${observed}    audio_interrupted

*** Keywords ***
Replay Recorded Session
    [Arguments]    ${path}    ${observed}
    ${frames}=    Read Transcript    ${path}
    ${sdk}=    Import Module    agents.realtime
    ${mock}=    Import Module    unittest.mock
    ${builtin}=    Import Module    builtins
    ${model}=    Call Method    ${sdk}    OpenAIRealtimeWebSocketModel
    ${wire}=    Call Method    ${mock}    AsyncMock
    ${listener}=    Call Method    ${mock}    AsyncMock
    ${player}=    Call Method    ${mock}    Mock
    &{playback}=    Create Dictionary
    Call Method    ${builtin}    setattr    ${player.get_state}    return_value    ${playback}
    Call Method    ${builtin}    setattr    ${model}    _websocket    ${wire}
    Call Method    ${builtin}    setattr    ${model}    _playback_tracker    ${player}
    Call Method    ${model}    add_listener    ${listener}
    &{tools}=    Create Dictionary
    @{session_events}=    Create List
    VAR    ${sent}    ${0}
    TRY
        FOR    ${i}    ${frame}    IN ENUMERATE    @{frames}
            ${event}=    Set Variable    ${frame}[event]
            IF    $frame["dir"] == "server"
                IF    $event["type"] == "input_audio_buffer.speech_started" and $i + 1 < len($frames)
                    Set Recorded Playback Offset    ${playback}    ${frames}[${i + 1}][event]
                END
                Call Method    ${model}    _handle_ws_event    ${event}
            ELSE
                # A server frame may already have caused the SDK to send the next client frame.
                IF    $sent == $wire.send.await_count
                    Send Recorded Client Action    ${sdk}    ${model}    ${event}    ${tools}    ${playback}
                END
                ${writes}=    Set Variable    ${wire.send.await_args_list}
                Should Be True    $sent < len($writes)    SDK did not send ${event}[type] at ${path} frame ${i}
                ${json}=    Import Module    json
                ${actual}=    Call Method    ${json}    loads    ${writes}[${sent}][0][0]
                Should Be Equal    ${actual}    ${event}    SDK write differs at ${path} frame ${i}
                VAR    ${sent}    ${sent + 1}
                IF    $event.get("item", {}).get("type") == "function_call_output"
                    Append To List    ${observed}    tool_output
                END
            END
            FOR    ${call}    IN    @{listener.on_event.await_args_list}
                ${notice}=    Set Variable    ${call}[0][0]
                Should Not Be Equal    ${notice.type}    error    SDK error at ${path} frame ${i}: ${notice}
                Should Not Be Equal    ${notice.type}    exception    SDK exception at ${path} frame ${i}: ${notice}
                Append To List    ${session_events}    ${notice.type}
                IF    $notice.type == "function_call"
                    Set To Dictionary    ${tools}    ${notice.call_id}    ${notice}
                ELSE IF    $notice.type == "audio"
                    Set To Dictionary    ${playback}    current_item_id=${notice.item_id}
                    ...    current_item_content_index=${notice.content_index}    elapsed_ms=${0}
                ELSE IF    $notice.type == "audio_interrupted"
                    Should Be Equal    ${notice.item_id}    ${playback}[current_item_id]
                    Append To List    ${observed}    audio_interrupted
                    Call Method    ${playback}    clear
                END
            END
            Call Method    ${listener.on_event}    reset_mock
        END
        Should Be True    $sent > 0 and $sent == $wire.send.await_count    Unmatched SDK writes in ${path}
        List Should Contain Value    ${session_events}    turn_ended
        Should Be Empty    ${tools}    Unanswered SDK tool calls in ${path}
    FINALLY
        Call Method    ${model}    close
    END

Set Recorded Playback Offset
    [Arguments]    ${playback}    ${event}
    # The capture records how much audio the client played when it truncated an item.
    IF    $event["type"] == "conversation.item.truncate"
        Set To Dictionary    ${playback}    elapsed_ms=${event}[audio_end_ms]
    END

Send Recorded Client Action
    [Arguments]    ${sdk}    ${model}    ${event}    ${tools}    ${playback}
    IF    $event.get("item", {}).get("type") == "function_call_output"
        ${item}=    Set Variable    ${event}[item]
        ${call}=    Pop From Dictionary    ${tools}    ${item}[call_id]
        ${action}=    Call Method    ${sdk}    RealtimeModelSendToolOutput    ${call}    ${item}[output]    ${False}
    ELSE IF    $event["type"] == "conversation.item.truncate"
        Set Recorded Playback Offset    ${playback}    ${event}
        ${action}=    Call Method    ${sdk}    RealtimeModelSendInterrupt
    ELSE
        &{message}=    Create Dictionary    type=${event}[type]    other_data=${event}
        ${action}=    Call Method    ${sdk}    RealtimeModelSendRawMessage    ${message}
    END
    Call Method    ${model}    send_event    ${action}
