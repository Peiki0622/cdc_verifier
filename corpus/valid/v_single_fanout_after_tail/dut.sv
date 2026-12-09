module v_single_fanout_after_tail (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    input  logic [2:0] mask_b,
    output logic [2:0] q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    end

    logic sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1 <= 1'b0;
            sync2 <= 1'b0;
        end else begin
            sync1 <= src_q;
            sync2 <= sync1;
        end
    end

    logic c0, c1, c2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            c0 <= 1'b0;
            c1 <= 1'b0;
            c2 <= 1'b0;
        end else begin
            c0 <= sync2 & mask_b[0];
            c1 <= sync2 | mask_b[1];
            c2 <= sync2 ^ mask_b[2];
        end
    end
    assign q_out = {c2, c1, c0};
endmodule
