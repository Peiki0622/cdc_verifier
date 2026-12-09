module v_reconv_mutex_fsm (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic sel_b_mode,
    input  logic step_en,
    output logic active_b
);
    // FSM transitions strictly through IDLE (2'b00 <-> 2'b01 and 2'b00 <-> 2'b10),
    // so `mode_x` and `mode_y` never flip on the same `clk_a` edge (at-most-1-bit change).
    logic mode_x, mode_y;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            mode_x <= 1'b0;
            mode_y <= 1'b0;
        end else if (step_en) begin
            if (mode_x || mode_y) begin
                mode_x <= 1'b0;
                mode_y <= 1'b0;
            end else if (sel_b_mode) begin
                mode_y <= 1'b1;
            end else begin
                mode_x <= 1'b1;
            end
        end
    end

    logic sx1, sx2, sy1, sy2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sx1 <= 1'b0; sx2 <= 1'b0;
            sy1 <= 1'b0; sy2 <= 1'b0;
            active_b <= 1'b0;
        end else begin
            sx1 <= mode_x; sx2 <= sx1;
            sy1 <= mode_y; sy2 <= sy1;
            active_b <= sx2 | sy2;
        end
    end
endmodule
